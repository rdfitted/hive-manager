use std::collections::HashSet;

use super::ClaimsError;

pub(super) fn normalize(pattern: &str, windows: bool) -> Result<String, ClaimsError> {
    let pattern = pattern.replace('\\', "/");
    if pattern.is_empty()
        || pattern.len() > 512
        || pattern.starts_with('/')
        || pattern.bytes().any(|b| b.is_ascii_control())
        || pattern.contains([':', '[', ']', '{', '}'])
    {
        return Err(ClaimsError::Invalid("invalid repository-relative glob"));
    }

    let mut components = Vec::new();
    for component in pattern.split('/').filter(|part| !part.is_empty()) {
        if matches!(component, "." | "..") || component != "**" && component.contains("**") {
            return Err(ClaimsError::Invalid(
                "invalid path component or recursive wildcard",
            ));
        }
        components.push(component);
    }
    let normalized = components.join("/");
    Ok(if windows {
        normalized.to_lowercase()
    } else {
        normalized
    })
}

pub(super) fn intersects(left: &str, right: &str) -> bool {
    let left: Vec<_> = left.split('/').collect();
    let right: Vec<_> = right.split('/').collect();
    let mut pending = vec![(0, 0)];
    let mut visited = HashSet::new();

    while let Some((i, j)) = pending.pop() {
        if !visited.insert((i, j)) {
            continue;
        }
        match (left.get(i), right.get(j)) {
            (None, None) => return true,
            (Some(&"**"), Some(&"**")) => pending.extend([(i + 1, j), (i, j + 1)]),
            (Some(&"**"), next) => {
                pending.push((i + 1, j));
                if next.is_some() {
                    pending.push((i, j + 1));
                }
            }
            (next, Some(&"**")) => {
                pending.push((i, j + 1));
                if next.is_some() {
                    pending.push((i + 1, j));
                }
            }
            (Some(a), Some(b)) if components_intersect(a, b) => pending.push((i + 1, j + 1)),
            _ => {}
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ComponentPrefix {
    Empty,
    Dot,
    DotDot,
    Valid,
}

impl ComponentPrefix {
    fn with(self, next: char) -> Self {
        match (self, next) {
            (Self::Empty, '.') => Self::Dot,
            (Self::Dot, '.') => Self::DotDot,
            _ => Self::Valid,
        }
    }
}

fn components_intersect(left: &str, right: &str) -> bool {
    let left: Vec<_> = left.chars().collect();
    let right: Vec<_> = right.chars().collect();
    let mut pending = vec![(0, 0, ComponentPrefix::Empty)];
    let mut visited = HashSet::new();

    while let Some((i, j, prefix)) = pending.pop() {
        if !visited.insert((i, j, prefix)) {
            continue;
        }
        let a = left.get(i).copied();
        let b = right.get(j).copied();
        if a.is_none() && b.is_none() && prefix == ComponentPrefix::Valid {
            return true;
        }
        if a == Some('*') {
            pending.push((i + 1, j, prefix));
        }
        if b == Some('*') {
            pending.push((i, j + 1, prefix));
        }
        if let (Some(a), Some(b)) = (a, b) {
            let witness = match (a, b) {
                ('*' | '?', '*' | '?') => 'a',
                ('*' | '?', literal) | (literal, '*' | '?') => literal,
                (a, b) if a == b => a,
                _ => continue,
            };
            pending.push((
                i + usize::from(a != '*'),
                j + usize::from(b != '*'),
                prefix.with(witness),
            ));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_globs_and_component_wildcards() {
        assert!(intersects("src/**", "src/a.rs"));
        assert!(intersects("src/**/a?.rs", "src/a1.rs"));
        assert!(intersects("src/**/a?.rs", "**/lib/a1.*"));
        assert!(intersects("**", "**"));
        assert!(!intersects("src/a/**", "src/b/**"));
        assert!(!intersects("src/*.rs", "src/nested/a.rs"));
        assert!(!intersects("foo/.*", "foo/?"));
    }

    #[test]
    fn windows_case_separators_and_invalid_globs() {
        let a = normalize(r"Src\Core\**", true).unwrap();
        let b = normalize("src/core/FILE.rs", true).unwrap();
        assert!(intersects(&a, &b));
        assert!(!intersects(&normalize("Src/**", false).unwrap(), "src/file.rs"));
        for input in ["", "../src", "/src", r"C:\src", "src/**foo", "src/[ab]"] {
            assert!(normalize(input, true).is_err(), "{input}");
        }
    }
}
