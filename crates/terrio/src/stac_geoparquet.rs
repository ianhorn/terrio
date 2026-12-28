// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Written from the STAC GeoParquet specification 1.1.0:
//   https://github.com/radiantearth/stac-geoparquet-spec
// No code is translated from its implementations.

//! STAC Items as STAC GeoParquet 1.1: a row per item, its properties as columns, its times as
//! timestamps, its geometry as WKB in OGC:CRS84, and its assets and links as nested columns.

use crate::drivers::vector::geojson::parse_geometry_value;
use crate::drivers::vector::geoparquet::ColumnOrderWriter;
use crate::stac_item::instant;
use crate::{Error, Result};
use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, ListArray, RecordBatch, StringArray, StructArray,
    TimestampMicrosecondArray,
};
use arrow_buffer::{NullBuffer, OffsetBuffer};
use arrow_schema::{DataType, Field, Fields, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use serde_json::{Value, json};
use std::sync::Arc;

/// The columns that are not properties, in order. `type` is optional, but stac-geoparquet reads items
/// back without it when the column is left out.
const MEMBERS: [&str; 7] = ["type", "id", "stac_version", "stac_extensions", "collection", "links", "assets"];
const GEOMETRY: &str = "geometry";
const BBOX: &str = "bbox";
/// The common metadata that are times.
const TIMES: [&str; 8] = ["datetime", "start_datetime", "end_datetime", "created", "updated", "expires", "published", "unpublished"];

/// The type of a JSON value's column.
#[derive(Debug, Clone, PartialEq)]
enum Type {
    Null,
    Bool,
    Int,
    Float,
    Text,
    Time,
    List(Box<Type>),
    Struct(Vec<(String, Type)>),
}

impl Type {
    fn of(value: &Value, path: &str, mixed: &mut Vec<String>) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.is_i64() => Self::Int,
            Value::Number(_) => Self::Float,
            Value::String(_) => Self::Text,
            Value::Array(values) => Self::List(Box::new(Self::all(values.iter(), path, mixed))),
            // Parquet has no group without fields.
            Value::Object(map) if map.is_empty() => Self::Null,
            Value::Object(map) => Self::Struct(map.iter().map(|(k, v)| (k.clone(), Self::of(v, &format!("{path}.{k}"), mixed))).collect()),
        }
    }

    fn all<'a>(values: impl Iterator<Item = &'a Value>, path: &str, mixed: &mut Vec<String>) -> Self {
        values.fold(Self::Null, |t, v| {
            let other = Self::of(v, path, mixed);
            t.with(other, path, mixed)
        })
    }

    /// The type of the values of both. Those that have none in common are written as text, and
    /// `path` is added to `mixed`.
    fn with(self, other: Self, path: &str, mixed: &mut Vec<String>) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (Self::Int, Self::Float) | (Self::Float, Self::Int) => Self::Float,
            (Self::List(a), Self::List(b)) => Self::List(Box::new(a.with(*b, path, mixed))),
            (Self::Struct(mut a), Self::Struct(b)) => {
                for (name, t) in b {
                    match a.iter_mut().find(|(n, _)| *n == name) {
                        Some((_, known)) => {
                            let path = format!("{path}.{name}");
                            *known = std::mem::replace(known, Self::Null).with(t, &path, mixed);
                        }
                        None => a.push((name, t)),
                    }
                }
                Self::Struct(a)
            }
            (a, b) if a == b => a,
            _ => {
                if !mixed.iter().any(|m| m == path) {
                    mixed.push(path.into());
                }
                Self::Text
            }
        }
    }
}

/// The column of `values`, null where they are absent or JSON null.
fn column(t: &Type, values: &[Option<&Value>]) -> ArrayRef {
    let valid = |present: fn(&Value) -> bool| NullBuffer::from_iter(values.iter().map(|v| v.is_some_and(present)));
    match t {
        Type::Null => Arc::new(StringArray::new_null(values.len())),
        Type::Bool => Arc::new(BooleanArray::from_iter(values.iter().map(|v| v.and_then(Value::as_bool)))),
        Type::Int => Arc::new(Int64Array::from_iter(values.iter().map(|v| v.and_then(Value::as_i64)))),
        Type::Float => Arc::new(Float64Array::from_iter(values.iter().map(|v| v.and_then(Value::as_f64)))),
        Type::Text => Arc::new(StringArray::from_iter(
            values.iter().map(|v| v.filter(|v| !v.is_null()).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))),
        )),
        Type::Time => {
            let micros = values.iter().map(|v| v.and_then(Value::as_str).and_then(instant).map(|ms| ms * 1000));
            Arc::new(TimestampMicrosecondArray::from_iter(micros).with_timezone("UTC"))
        }
        Type::List(inner) => {
            let lists = values.iter().map(|v| v.and_then(Value::as_array));
            let children: Vec<Option<&Value>> = lists.clone().flatten().flatten().map(Some).collect();
            let child = column(inner, &children);
            let field = Arc::new(Field::new("element", child.data_type().clone(), true));
            let offsets = OffsetBuffer::from_lengths(lists.map(|l| l.map_or(0, Vec::len)));
            Arc::new(ListArray::new(field, offsets, child, Some(valid(Value::is_array))))
        }
        Type::Struct(fields) => {
            let (fields, columns): (Vec<Field>, Vec<ArrayRef>) = fields
                .iter()
                .map(|(name, t)| {
                    let children: Vec<_> = values.iter().map(|v| v.and_then(|v| v.get(name))).collect();
                    let child = column(t, &children);
                    (Field::new(name, child.data_type().clone(), true), child)
                })
                .unzip();
            Arc::new(StructArray::new(fields.into(), columns, Some(valid(Value::is_object))))
        }
    }
}

/// Encodes `items` as a STAC GeoParquet file.
pub(crate) fn to_bytes(items: &[Value]) -> Result<Vec<u8>> {
    let error = |e: &dyn std::fmt::Display| Error::InvalidData(format!("STAC GeoParquet: {e}"));
    let text = |names: &[&str]| Type::Struct(names.iter().map(|n| (n.to_string(), Type::Text)).collect());
    // The columns whose types the specification gives are of those types even when no item has a value.
    let mut columns: Vec<(&str, Type)> = MEMBERS
        .iter()
        .map(|&name| {
            let t = match name {
                "stac_extensions" => Type::List(Box::new(Type::Text)),
                "links" => Type::List(Box::new(text(&["href", "rel", "type", "title"]))),
                _ => Type::Null,
            };
            (name, t)
        })
        .collect();
    let mut mixed = Vec::new();
    for item in items {
        for (name, t) in &mut columns[..MEMBERS.len()] {
            if let Some(value) = item.get(*name) {
                let other = Type::of(value, name, &mut mixed);
                *t = std::mem::replace(t, Type::Null).with(other, name, &mut mixed);
            }
        }
        for (name, value) in item["properties"].as_object().into_iter().flatten() {
            if MEMBERS.contains(&name.as_str()) || [GEOMETRY, BBOX, "properties"].contains(&name.as_str()) {
                return Err(error(&format!("the property '{name}' has the name of a member of an item, which its columns cannot hold")));
            }
            let other = Type::of(value, name, &mut mixed);
            match columns[MEMBERS.len()..].iter_mut().find(|(n, _)| n == name) {
                Some((_, t)) => *t = std::mem::replace(t, Type::Null).with(other, name, &mut mixed),
                None => columns.push((name, other)),
            }
        }
    }
    if !items.iter().any(|item| item.get("collection").is_some()) {
        columns.retain(|(name, _)| *name != "collection");
    }
    if !mixed.is_empty() {
        crate::warnings::warn(format!("STAC GeoParquet: values of several types are written as text: {}", mixed.join(", ")));
    }

    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for (name, mut t) in columns {
        let member = MEMBERS.contains(&name);
        let values: Vec<_> = items.iter().map(|item| if member { item.get(name) } else { item["properties"].get(name) }).collect();
        let is_time = |v: &&Value| v.is_null() || v.as_str().is_some_and(|s| instant(s).is_some());
        if !member && TIMES.contains(&name) && values.iter().flatten().all(is_time) {
            t = Type::Time;
        }
        let array = column(&t, &values);
        fields.push(Field::new(name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let (geometry, types) = geometries(items)?;
    let (bbox, extent) = bounds(items);
    // Beside the ids, where the item has them.
    for (name, array) in [(BBOX, bbox), (GEOMETRY, geometry)] {
        fields.insert(4, Field::new(name, array.data_type().clone(), true));
        arrays.insert(4, array);
    }
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(|e| error(&e))?;

    let corner = |name: &str| json!([BBOX, name]);
    let mut primary = json!({
        "encoding": "WKB",
        "geometry_types": types,
        "covering": { "bbox": { "xmin": corner("xmin"), "ymin": corner("ymin"), "xmax": corner("xmax"), "ymax": corner("ymax") } },
    });
    if let Some(extent) = extent {
        primary["bbox"] = json!(extent);
    }
    let geo = json!({ "version": "1.1.0", "primary_column": GEOMETRY, "columns": { GEOMETRY: primary } });
    let metadata = [("geo", geo), ("stac-geoparquet", json!({ "version": "1.1.0" }))];
    let properties = WriterProperties::builder()
        .set_compression(compression())
        .set_key_value_metadata(Some(metadata.map(|(key, value)| KeyValue::new(key.into(), value.to_string())).into()))
        .build();
    let mut writer = ArrowWriter::try_new(ColumnOrderWriter::new(Vec::new()), batch.schema(), Some(properties)).map_err(|e| error(&e))?;
    let leaves = parquet::arrow::ArrowSchemaConverter::new().convert(&batch.schema()).map_err(|e| error(&e))?.num_columns();
    writer.inner_mut().set_columns(leaves);
    writer.write(&batch).map_err(|e| error(&e))?;
    Ok(writer.into_inner().map_err(|e| error(&e))?.finish()?)
}

fn compression() -> Compression {
    #[cfg(feature = "libzstd")]
    return Compression::ZSTD(Default::default());
    #[cfg(not(feature = "libzstd"))]
    return Compression::SNAPPY;
}

/// The items' geometries as WKB, and the types among them.
fn geometries(items: &[Value]) -> Result<(ArrayRef, Vec<&str>)> {
    let mut types: Vec<&str> = Vec::new();
    let mut encoded = Vec::with_capacity(items.len());
    for item in items {
        let geometry = &item[GEOMETRY];
        if geometry.is_null() {
            encoded.push(None);
            continue;
        }
        if let Some(name) = geometry["type"].as_str().filter(|name| !types.contains(name)) {
            types.push(name);
        }
        encoded.push(Some(parse_geometry_value(geometry)?.to_wkb()));
    }
    types.sort_unstable();
    Ok((Arc::new(BinaryArray::from_iter(encoded)), types))
}

/// The items' bounding boxes, and their extent. That of a box across the antimeridian, whose west is
/// greater than its east, is every longitude.
fn bounds(items: &[Value]) -> (ArrayRef, Option<[f64; 4]>) {
    let boxes: Vec<Option<[f64; 4]>> = items.iter().map(|item| serde_json::from_value(item[BBOX].clone()).ok()).collect();
    let extent = boxes.iter().flatten().map(|&[w, s, e, n]| if w > e { [-180.0, s, 180.0, n] } else { [w, s, e, n] });
    let extent = extent.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
    let names = ["xmin", "ymin", "xmax", "ymax"];
    let fields: Fields = names.iter().map(|name| Field::new(*name, DataType::Float64, true)).collect();
    let columns = (0..4).map(|i| Arc::new(Float64Array::from_iter(boxes.iter().map(|b| b.map(|b| b[i])))) as ArrayRef).collect();
    let valid = NullBuffer::from_iter(boxes.iter().map(Option::is_some));
    (Arc::new(StructArray::new(fields, columns, Some(valid))), extent)
}
