//! The YAML block at the top of a markdown file, between two `---` lines:
//! a `SKILL.md`'s name and description, or an agent file's fields. Keys a
//! reader does not know, such as Claude Code's `allowed-tools`, are ignored.

use serde_norway::Value;

#[derive(Debug, Default, PartialEq)]
pub struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// The name and description in `text`'s frontmatter, and the body after
/// it. A file without one is all body.
pub fn split(text: &str) -> Result<(Frontmatter, &str), String> {
    let (value, body) = parse(text)?;
    let frontmatter = Frontmatter {
        name: field(&value, "name"),
        description: field(&value, "description"),
    };
    Ok((frontmatter, body))
}

/// The frontmatter of `text` as YAML and the body after it, for readers
/// that need more than a name and a description. A file without one gives
/// `Value::Null` and is all body.
pub fn parse(text: &str) -> Result<(Value, &str), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return Ok((Value::Null, text));
    };
    let (yaml, body) = close(rest).ok_or("frontmatter has no closing ---")?;
    let value = match serde_norway::from_str::<Value>(yaml) {
        Ok(value) => value,
        // Retry the way opencode does: plain values with a colon in them,
        // or that open with a tag such as `[Beta] text`, are the usual
        // reasons hand-written frontmatter is not valid YAML.
        Err(first) => serde_norway::from_str::<Value>(&sanitize(yaml))
            .map_err(|_| format!("frontmatter is not valid YAML: {first}"))?,
    };
    Ok((value, body))
}

/// A string field of the frontmatter, trimmed; `None` when missing, not a
/// string, or blank.
pub fn field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// A whole-number field of the frontmatter; `None` when missing or not
/// a number.
pub fn number(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// Splits at the closing `---` line into the YAML and the body after it.
fn close(rest: &str) -> Option<(&str, &str)> {
    let mut start = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&rest[..start], &rest[start + line.len()..]));
        }
        start += line.len();
    }
    None
}

/// Turns `key: value: with colons` and `key: [Tag] text` into block
/// scalars, which YAML takes as plain text.
fn sanitize(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len());
    for line in yaml.lines() {
        match top_level_pair(line) {
            Some((key, value)) if is_text(line, value) => {
                out.push_str(&format!("{key}: |-\n  {value}\n"));
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// `key: value` at the start of a line, with a plain identifier as key.
fn top_level_pair(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let identifier = key.chars().enumerate().all(|(i, c)| {
        c == '_' || c == '-' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
    });
    (identifier && !key.is_empty()).then(|| (key, value.trim()))
}

/// Whether `value`, on `line`, is text the author meant as a string but
/// YAML does not read as one.
fn is_text(line: &str, value: &str) -> bool {
    if value.starts_with(['"', '\'', '|', '>']) {
        return false;
    }
    if !value.starts_with(['[', '{']) {
        return value.contains(':');
    }
    // A flow list or map followed by more text, as `[Beta] Does X` is.
    // `tools: [read, write]` parses on its own and stays a list, and one
    // left unclosed is still an error.
    let tagged = value
        .match_indices([']', '}'])
        .any(|(at, _)| !value[at + 1..].trim().is_empty());
    tagged && serde_norway::from_str::<Value>(line).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn front(name: &str, description: &str) -> Frontmatter {
        Frontmatter {
            name: Some(name.into()),
            description: Some(description.into()),
        }
    }

    #[test]
    fn reads_name_description_and_body() {
        let text = "---\nname: review\ndescription: Review a diff\nallowed-tools: [Read]\n---\n# Review\n\nSteps.\n";

        assert_eq!(
            split(text),
            Ok((front("review", "Review a diff"), "# Review\n\nSteps.\n"))
        );
    }

    #[test]
    fn block_scalars_and_crlf_are_fine() {
        let text = "---\r\nname: review\r\ndescription: >-\r\n  Review a diff\r\n  carefully\r\n---\r\nbody";

        assert_eq!(
            split(text),
            Ok((front("review", "Review a diff carefully"), "body"))
        );
    }

    #[test]
    fn unquoted_colons_are_rescued() {
        let text =
            "---\nname: research\ndescription: Use when: the user asks about opencode\n---\nbody";

        assert_eq!(
            split(text),
            Ok((
                front("research", "Use when: the user asks about opencode"),
                "body"
            ))
        );
    }

    #[test]
    fn a_leading_tag_is_text() {
        let text = "---\nname: beta\ndescription: [Beta] Does X\ntools: [read, write]\n---\nbody";

        let (value, body) = parse(text).expect("parses");

        assert_eq!(body, "body");
        assert_eq!(
            field(&value, "description").as_deref(),
            Some("[Beta] Does X")
        );
        assert_eq!(
            value.get("tools"),
            Some(&serde_norway::from_str::<Value>("[read, write]").expect("a list"))
        );
        assert_eq!(
            split("---\nname: x\ndescription: {Tag} Use when: asked\n---\nbody"),
            Ok((front("x", "{Tag} Use when: asked"), "body"))
        );
    }

    #[test]
    fn without_frontmatter_it_is_all_body() {
        assert_eq!(
            split("# Just markdown\n"),
            Ok((Frontmatter::default(), "# Just markdown\n"))
        );
        assert_eq!(
            split("---\n---\nbody"),
            Ok((Frontmatter::default(), "body"))
        );
    }

    #[test]
    fn broken_frontmatter_is_an_error() {
        assert!(split("---\nname: x\n").is_err());
        assert!(split("---\nname: [unclosed\n---\nbody").is_err());
    }
}
