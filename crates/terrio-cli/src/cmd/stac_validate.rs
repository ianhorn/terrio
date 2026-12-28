//! `terrio stac-validate` (also exposed automatically as an MCP tool).

use terrio::stac_validate::{StacIssue, StacValidation, StacValidationOptions, validate_stac};
use terrio::{Error, Result};

#[derive(clap::Args)]
pub struct Args {
    /// The STAC items, collections, catalogs or lists of them (such as API search results) to
    /// validate: paths, URLs or cloud objects. A local file name can have the wildcards * and ?.
    #[arg(required = true)]
    inputs: Vec<String>,
    /// Also check that the assets and links exist, reading one byte of each remote file.
    #[arg(long)]
    check_links: bool,
    /// Print the results as a JSON array: for each input its validity, type, errors, warnings and
    /// schemas.
    #[arg(long)]
    json: bool,
}

pub fn run(a: Args) -> Result<()> {
    let options = StacValidationOptions { check_links: a.check_links };
    let mut inputs = Vec::new();
    for input in &a.inputs {
        inputs.extend(expand(input)?);
    }
    let mut reports = Vec::new();
    let mut valid = 0;
    for input in &inputs {
        let shown = terrio::vsi::redact_diagnostic_location(input);
        // One input that cannot be read does not keep the others from being validated.
        let result = super::quiet(|| validate_stac(input, &options));
        valid += usize::from(result.as_ref().is_ok_and(|r| r.valid));
        if a.json {
            let mut report = match &result {
                Ok(report) => serde_json::to_value(report).map_err(|e| Error::InvalidData(e.to_string()))?,
                Err(e) => serde_json::json!({ "valid": false, "error": e.to_string() }),
            };
            report["input"] = shown.to_string().into();
            reports.push(report);
        } else {
            match &result {
                Ok(report) => print(&shown, report),
                Err(e) => println!("{shown} could not be validated: {e}"),
            }
        }
    }
    if a.json {
        println!("{}", serde_json::to_string_pretty(&reports).map_err(|e| Error::InvalidData(e.to_string()))?);
    } else if inputs.len() > 1 {
        println!("{valid} of {} valid", inputs.len());
    }
    super::set_exit_code(if valid == inputs.len() { 0 } else { 1 });
    Ok(())
}

fn print(input: &str, report: &StacValidation) {
    let several = report.count != 1;
    let what = if several { format!("{} of {}", report.kind, report.count) } else { report.kind.to_string() };
    let links = report.links_checked.map(|n| format!(", {n} links exist")).unwrap_or_default();
    println!("{input} is {} ({what}{links})", if report.valid { "valid STAC" } else { "NOT valid STAC" });
    let line = |label: &str, issue: &StacIssue| {
        let at = if issue.path.is_empty() { String::new() } else { format!("{}: ", issue.path) };
        let id = issue.id.as_ref().filter(|_| several).map(|id| format!(" [{id}]")).unwrap_or_default();
        let schema = issue.schema.as_ref().map(|s| format!(" ({s})")).unwrap_or_default();
        println!(" - {label}{at}{}{id}{schema}", issue.message);
    };
    report.errors.iter().for_each(|e| line("", e));
    report.warnings.iter().for_each(|w| line("warning: ", w));
}

/// The files that a local name with wildcards in its last part matches, as shells other than
/// PowerShell and cmd expand it; any other name as it is.
fn expand(input: &str) -> Result<Vec<String>> {
    let path = std::path::Path::new(input);
    let Some(pattern) = path.file_name().and_then(|n| n.to_str()).filter(|n| n.contains(['*', '?'])) else {
        return Ok(vec![input.to_string()]);
    };
    if input.contains("://") || input.starts_with("/vsi") || path.exists() {
        return Ok(vec![input.to_string()]);
    }
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder.unwrap_or(std::path::Path::new(".")))? {
        let name = entry?.file_name();
        if name.to_str().is_some_and(|name| matches(pattern, name)) {
            found.push(folder.map_or_else(|| name.clone().into(), |f| f.join(&name)).to_string_lossy().into_owned());
        }
    }
    if found.is_empty() {
        return Err(Error::InvalidArgument(format!("no file matches '{input}'")));
    }
    found.sort();
    Ok(found)
}

/// Whether `name` matches a `pattern` of `*` (any text) and `?` (any character).
fn matches(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n, mut star) = (0, 0, None);
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(c) if *c == '?' || *c == name[n] => (p, n) = (p + 1, n + 1),
            // Let the last `*` take one more character.
            _ => match star {
                Some((at, from)) => {
                    star = Some((at, from + 1));
                    (p, n) = (at + 1, from + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn wildcards_match_whole_names() {
        for (pattern, name) in [("*.json", "a.json"), ("a?c*", "abc"), ("*a*b", "xaab"), ("*", ""), ("N1*_?.json", "N170_1.json")] {
            assert!(matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [("*.json", "a.json.bak"), ("a?c", "ac"), ("*a*b", "xaba"), ("a", "ab")] {
            assert!(!matches(pattern, name), "{pattern} {name}");
        }
    }
}
