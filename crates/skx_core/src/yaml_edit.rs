//! Edits one entry of a two-level YAML map in place, leaving the rest of the
//! text alone.
//!
//! Goose keeps its MCP servers in the same `config.yaml` as the user's model,
//! provider and security settings. Parsing and re-serializing that file would
//! drop every comment in it, so this splices lines instead.
//!
//! Splicing YAML by line is only safe for the block style people and tools
//! normally write. Rather than handle every other style, [`set`] and
//! [`remove`] re-parse their own output and refuse unless it differs from the
//! original in exactly the intended entry.

use serde_yaml::{Mapping, Value};

/// Why an edit was refused. The text is unchanged in every case.
#[derive(Debug)]
pub enum EditError {
    Parse(serde_yaml::Error),
    /// Valid YAML, in a layout this can't edit without risking the rest.
    Layout,
}

impl From<serde_yaml::Error> for EditError {
    fn from(error: serde_yaml::Error) -> Self {
        Self::Parse(error)
    }
}

/// The value of `section.key`, if present.
pub fn get(text: &str, section: &str, key: &str) -> Result<Option<Value>, EditError> {
    let root = parse(text)?;
    Ok(root.get(section).and_then(|s| s.get(key)).cloned())
}

/// Returns `text` with `section.key` set to `value`.
pub fn set(text: &str, section: &str, key: &str, value: &Value) -> Result<String, EditError> {
    let mut expected = parse(text)?;
    let entries = expected
        .entry(section.into())
        .or_insert(Value::Mapping(Mapping::new()));
    if entries.is_null() {
        *entries = Value::Mapping(Mapping::new());
    }
    entries
        .as_mapping_mut()
        .ok_or(EditError::Layout)?
        .insert(key.into(), value.clone());

    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    match Section::find(&lines, section) {
        Some(found) => {
            let block = render(key, value, found.indent)?;
            let at = match found.entry(&lines, key) {
                Some(entry) => {
                    lines.drain(entry.clone());
                    entry.start
                }
                None => found.end,
            };
            if found.is_empty() {
                // `extensions: {}` can't take an indented block as it is.
                lines[found.header] = format!("{section}:");
            }
            lines.splice(at..at, block);
        }
        None => {
            lines.push(format!("{section}:"));
            lines.extend(render(key, value, 2)?);
        }
    }
    verified(lines, text, &expected)
}

/// Returns `text` without `section.key`.
pub fn remove(text: &str, section: &str, key: &str) -> Result<String, EditError> {
    let mut expected = parse(text)?;
    let Some(entries) = expected.get_mut(section).and_then(Value::as_mapping_mut) else {
        return Ok(text.to_string());
    };
    if entries.shift_remove(key).is_none() {
        return Ok(text.to_string());
    }
    let emptied = entries.is_empty();

    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let found = Section::find(&lines, section).ok_or(EditError::Layout)?;
    let entry = found.entry(&lines, key).ok_or(EditError::Layout)?;
    lines.drain(entry);
    if emptied {
        // A bare `extensions:` would read back as null, not as empty.
        lines[found.header] = format!("{section}: {{}}");
    }
    verified(lines, text, &expected)
}

fn parse(text: &str) -> Result<Mapping, EditError> {
    match serde_yaml::from_str(text)? {
        Value::Null => Ok(Mapping::new()), // empty, or only comments
        Value::Mapping(map) => Ok(map),
        _ => Err(EditError::Layout),
    }
}

fn verified(lines: Vec<String>, original: &str, expected: &Mapping) -> Result<String, EditError> {
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = lines.join(newline);
    text.push_str(newline);
    match parse(&text) {
        Ok(actual) if actual == *expected => Ok(text),
        _ => Err(EditError::Layout),
    }
}

/// `key: value` as block-style lines, indented to sit inside a section.
fn render(key: &str, value: &Value, indent: usize) -> Result<Vec<String>, EditError> {
    let entry = Mapping::from_iter([(Value::from(key), value.clone())]);
    let pad = " ".repeat(indent);
    Ok(serde_yaml::to_string(&entry)?
        .lines()
        .map(|line| format!("{pad}{line}"))
        .collect())
}

/// Where a top-level block map sits, as line numbers.
struct Section {
    header: usize,
    /// One past its last content line.
    end: usize,
    /// Indentation of its keys.
    indent: usize,
}

impl Section {
    fn find(lines: &[String], name: &str) -> Option<Self> {
        let header = lines.iter().position(|line| is_key(line, name))?;
        let end = block_end(lines, header + 1, 1);
        let indent = lines[header + 1..end]
            .iter()
            .find(|line| is_content(line))
            .map_or(2, |line| indent_of(line));
        Some(Self {
            header,
            end,
            indent,
        })
    }

    fn is_empty(&self) -> bool {
        self.end == self.header + 1
    }

    fn entry(&self, lines: &[String], key: &str) -> Option<std::ops::Range<usize>> {
        let start = (self.header + 1..self.end).find(|&i| {
            indent_of(&lines[i]) == self.indent && is_key(&lines[i][self.indent..], key)
        })?;
        let end = block_end(lines, start + 1, self.indent + 1).min(self.end);
        Some(start..end)
    }
}

/// One past the last content line, from `start`, indented by at least
/// `min_indent`. Trailing blanks and comments belong to whatever follows.
fn block_end(lines: &[String], start: usize, min_indent: usize) -> usize {
    let mut end = start;
    for (i, line) in lines.iter().enumerate().skip(start) {
        if !is_content(line) {
            continue;
        }
        if indent_of(line) < min_indent {
            break;
        }
        end = i + 1;
    }
    end
}

fn is_content(line: &str) -> bool {
    let line = line.trim_start();
    !line.is_empty() && !line.starts_with('#')
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Whether `line` starts the entry `key`, in any of the ways to quote it.
fn is_key(line: &str, key: &str) -> bool {
    [key.to_string(), format!("'{key}'"), format!("\"{key}\"")]
        .iter()
        .any(|form| {
            line.strip_prefix(form.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\r']))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\
# My model
GOOSE_MODEL: x  # fast
extensions:
  # keep this one
  developer:
    enabled: true
    type: builtin

  srv:
    cmd: old
    args:
    - a

# Security
SECURITY: true
";

    fn value(cmd: &str) -> Value {
        serde_yaml::from_str(&format!("{{cmd: {cmd}}}")).unwrap()
    }

    #[test]
    fn replacing_an_entry_changes_only_its_lines() {
        let edited = set(CONFIG, "extensions", "srv", &value("new")).unwrap();
        assert_eq!(
            edited,
            CONFIG.replace("cmd: old\n    args:\n    - a", "cmd: new")
        );
    }

    #[test]
    fn adding_then_removing_an_entry_restores_the_file() {
        let added = set(CONFIG, "extensions", "other", &value("c")).unwrap();
        assert!(added.contains("    - a\n  other:\n    cmd: c\n\n# Security"));
        assert_eq!(remove(&added, "extensions", "other").unwrap(), CONFIG);
    }

    #[test]
    fn a_missing_or_empty_section_is_filled_in() {
        for text in [
            "",
            "# note\n",
            "a: 1\n",
            "extensions: {}\na: 1\n",
            "extensions:\n",
        ] {
            let edited = set(text, "extensions", "srv", &value("c")).unwrap();
            let found = get(&edited, "extensions", "srv").unwrap();
            assert_eq!(found, Some(value("c")), "{text:?} -> {edited:?}");
            // And emptied again, it reads as an empty map rather than null.
            let emptied = remove(&edited, "extensions", "srv").unwrap();
            assert!(emptied.contains("extensions: {}"), "{emptied:?}");
        }
    }

    #[test]
    fn a_layout_that_cannot_be_spliced_is_refused() {
        for text in [
            "extensions: {srv: {cmd: a}, b: {cmd: c}}\n",
            "{extensions: {srv: {cmd: a}}}\n",
            "extensions: [srv]\n",
            "- a list\n",
        ] {
            let result = set(text, "extensions", "srv", &value("new"));
            assert!(matches!(result, Err(EditError::Layout)), "{text:?}");
        }
        assert!(matches!(
            set("a: [", "extensions", "srv", &value("new")),
            Err(EditError::Parse(_))
        ));
    }
}
