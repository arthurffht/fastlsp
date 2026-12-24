//! Path patterns of the `path_filter` and `exclude` options, and the split between production
//! code and everything written around it.

/// Directories holding code that supports the production code of a project.
const SECONDARY_DIRS: &[&str] = &[
    "docs",
    "docs_src",
    "tests",
    "test",
    "__tests__",
    "__mocks__",
    "__fixtures__",
    "spec",
    "examples",
    "example",
    "benches",
    "bench",
    "benchmarks",
    "fixtures",
    "testdata",
    "vendor",
    "node_modules",
];

/// Returns true if the workspace-relative `path` (with forward slashes) is production code
/// rather than documentation, tests, examples, benchmarks or third-party code.
pub fn is_production_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", &path));
    !dirs.split('/').any(is_secondary_dir) && !is_test_file(name)
}

fn is_secondary_dir(dir: &str) -> bool {
    SECONDARY_DIRS.contains(&dir)
        || ["-test", "_test", "-tests", "_tests"]
            .iter()
            .any(|suffix| dir.ends_with(suffix))
}

/// Recognizes the names that test runners pick up next to the code they test.
fn is_test_file(name: &str) -> bool {
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    match extension {
        "py" | "pyi" => stem == "conftest" || stem.starts_with("test_") || stem.ends_with("_test"),
        "go" => stem.ends_with("_test"),
        "rs" => stem == "tests",
        _ => stem.ends_with(".test") || stem.ends_with(".spec"),
    }
}

/// Splits comma-separated patterns, which may also have been given one by one.
pub fn split_patterns<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Vec<String> {
    values
        .into_iter()
        .flat_map(|value| {
            value
                .as_ref()
                .split(',')
                .map(|pattern| pattern.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|pattern| !pattern.is_empty())
        .collect()
}

/// A single path pattern: a glob, the start of a path, or a part of one.
///
/// Matching ignores ASCII case. A pattern applies to a directory and everything below it, and
/// at any depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathPattern {
    text: String,
    absolute: bool,
}

impl PathPattern {
    pub fn new(pattern: &str) -> Self {
        let text = pattern.replace('\\', "/").to_ascii_lowercase();
        let text = text.strip_prefix("./").unwrap_or(&text).to_string();
        let absolute = text.starts_with('/') || text.as_bytes().get(1) == Some(&b':');
        Self { text, absolute }
    }

    /// Tests a file known by its path `relative` to the workspace and its `absolute` path,
    /// both with forward slashes.
    pub fn matches(&self, relative: &str, absolute: &str) -> bool {
        let path = if self.absolute { absolute } else { relative }.to_ascii_lowercase();
        if self.text.contains(['*', '?']) {
            component_starts(&path).any(|start| glob_matches(&self.text, &path[start..]))
        } else if self.absolute {
            path.starts_with(&self.text)
        } else if self.text.contains('/') {
            component_starts(&path).any(|start| path[start..].starts_with(&self.text))
        } else {
            path.contains(&self.text)
        }
    }
}

/// Byte offsets at which a component of `path` starts.
fn component_starts(path: &str) -> impl Iterator<Item = usize> + '_ {
    std::iter::once(0).chain(path.match_indices('/').map(|(at, _)| at + 1))
}

/// Tests whether `pattern` matches `path` or one of its parent directories. `?` stands for
/// one character and `*` for any number of them within a component, `**` also crosses
/// components.
fn glob_matches(pattern: &str, path: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Token {
        Char(char),
        AnyChar,
        AnyInComponent,
        Anything,
        /// `**/`: any number of whole components, including none.
        AnyDirs,
    }

    let mut tokens = Vec::new();
    let mut rest = pattern;
    while let Some(first) = rest.chars().next() {
        let (token, length) = if rest.starts_with("**/") {
            (Token::AnyDirs, 3)
        } else if rest.starts_with("**") {
            (Token::Anything, 2)
        } else {
            let token = match first {
                '*' => Token::AnyInComponent,
                '?' => Token::AnyChar,
                other => Token::Char(other),
            };
            (token, first.len_utf8())
        };
        tokens.push(token);
        rest = &rest[length..];
    }
    // `dir/*/` means the directories themselves, that is whatever is in them.
    if tokens.last() == Some(&Token::Char('/')) {
        tokens.push(Token::Anything);
    }

    // `reached[i]`: the first `i` tokens match the text read so far. Repeating tokens can
    // match nothing, which `skip` accounts for.
    let skip = |reached: &mut Vec<bool>, at_component_start: bool| {
        for (i, token) in tokens.iter().enumerate() {
            let optional = match token {
                Token::AnyInComponent | Token::Anything => true,
                Token::AnyDirs => at_component_start,
                Token::Char(_) | Token::AnyChar => false,
            };
            if reached[i] && optional {
                reached[i + 1] = true;
            }
        }
    };
    let mut reached = vec![false; tokens.len() + 1];
    reached[0] = true;
    skip(&mut reached, true);
    for c in path.chars() {
        if c == '/' && reached[tokens.len()] {
            return true;
        }
        let mut next = vec![false; tokens.len() + 1];
        for (i, token) in tokens.iter().enumerate().filter(|(i, _)| reached[*i]) {
            match token {
                Token::Char(expected) => next[i + 1] |= *expected == c,
                Token::AnyChar => next[i + 1] |= c != '/',
                Token::AnyInComponent => next[i] |= c != '/',
                Token::Anything | Token::AnyDirs => next[i] = true,
            }
        }
        skip(&mut next, c == '/');
        reached = next;
    }
    reached[tokens.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, path: &str) -> bool {
        PathPattern::new(pattern).matches(path, &format!("/work/fastapi/{path}"))
    }

    #[test]
    fn production_code_is_told_from_supporting_code() {
        for path in [
            "fastapi/routing.py",
            "fastapi/testclient.py",
            "src/context.ts",
            "crates/searcher/src/lib.rs",
            // Only whole directory names count.
            "src/attestation/latest.ts",
            "src/spec.ts",
            "main.go",
        ] {
            assert!(is_production_path(path), "{path}");
        }
        for path in [
            "docs/conf.py",
            "docs_src/body/tutorial001.py",
            "tests/test_routing.py",
            "pkg/Tests/helper.py",
            "src/__tests__/context.ts",
            "crates/searcher/examples/search.rs",
            "crates/ignore/benches/walk.rs",
            "runtime-tests/node/index.ts",
            "vendor/lib/a.go",
            "node_modules/typescript/lib/lib.d.ts",
            "src/context.test.ts",
            "src/dom/context.spec.tsx",
            "app/test_models.py",
            "app/conftest.py",
            "pkg/server_test.go",
            "src/parser/tests.rs",
        ] {
            assert!(!is_production_path(path), "{path}");
        }
    }

    #[test]
    fn patterns_are_split_at_commas() {
        assert_eq!(
            split_patterns(["docs_src, tests/", "", "*.md,"]),
            ["docs_src", "tests/", "*.md"]
        );
    }

    #[test]
    fn plain_patterns_match_prefixes_and_parts() {
        assert!(matches("fastapi/", "fastapi/routing.py"));
        assert!(matches(".\\fastapi\\rout", "fastapi/routing.py"));
        assert!(matches("src/", "packages/a/src/index.ts"));
        assert!(!matches("api/", "fastapi/routing.py"));
        assert!(!matches("fastapi/", "tests/test_fastapi.py"));
        // The location of the workspace itself does not count.
        assert!(!matches("fastapi", "tests/main.py"));

        assert!(matches("rout", "fastapi/routing.py"));
        assert!(matches("DOCS_SRC", "docs_src/a/b.py"));
        assert!(!matches("docs_src", "docs/a.py"));
    }

    #[test]
    fn absolute_patterns_match_the_full_path() {
        assert!(matches("/work/fastapi/tests", "tests/main.py"));
        assert!(!matches("/work/fastapi/tests", "docs/main.py"));
        assert!(matches("/work/*/tests", "tests/main.py"));
        let pattern = PathPattern::new("C:\\Src\\app\\lib");
        assert!(pattern.matches("lib/a.ts", "c:/src/app/lib/a.ts"));
    }

    #[test]
    fn globs_match_files_and_everything_below_directories() {
        assert!(matches("*.py", "fastapi/openapi/utils.py"));
        assert!(!matches("*.py", "fastapi/py.typed"));
        assert!(matches("test_*", "tests/deep/test_a.py"));
        assert!(matches("fastapi/*.py", "fastapi/routing.py"));
        assert!(!matches("fastapi/*.py", "fastapi/openapi/utils.py"));
        assert!(matches("fastapi/**/*.py", "fastapi/openapi/utils.py"));
        assert!(matches("fastapi/**/*.py", "fastapi/routing.py"));
        assert!(matches("**/openapi/**", "fastapi/openapi/utils.py"));
        assert!(matches("docs_src/*", "docs_src/body/tutorial001.py"));
        assert!(matches("docs*/", "docs_src/body/tutorial001.py"));
        assert!(!matches("docs*/", "docs.py"));
        assert!(matches("rout?ng.py", "fastapi/routing.py"));
        assert!(!matches("**/routing", "fastapi/routing.py"));
        assert!(matches("**", "a.py"));
    }
}
