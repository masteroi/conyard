//! Finds likely secrets in the lines a patch adds, without keeping their value.
//! Pure: only the patch text is read, and a finding holds a file, a line and a kind.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub file: String,
    pub line: usize,
    pub kind: &'static str,
}

/// Reports the likely secrets on added lines of a git patch, in patch order.
pub fn find(patch: &str) -> Vec<Leak> {
    let mut found = Vec::new();
    let mut file = String::new();
    let mut line_no = 0;
    // Lines of the hunk still to come, so an added `++ x` is not read as a header.
    let (mut old_left, mut new_left) = (0, 0);
    for raw in patch.lines() {
        if old_left == 0 && new_left == 0 {
            if let Some(path) = raw.strip_prefix("+++ ") {
                let path = path.trim().trim_matches('"');
                file = path.strip_prefix("b/").unwrap_or(path).to_string();
            } else if let Some((start, old, new)) = hunk(raw) {
                (line_no, old_left, new_left) = (start, old, new);
            }
            continue;
        }
        let added = match raw.as_bytes().first() {
            Some(b'+') => true,
            Some(b'-') => {
                old_left = old_left.saturating_sub(1);
                continue;
            }
            Some(b'\\') => continue,
            _ => {
                old_left = old_left.saturating_sub(1);
                false
            }
        };
        new_left = new_left.saturating_sub(1);
        if added && let Some(kind) = classify(&raw[1..]) {
            found.push(Leak {
                file: file.clone(),
                line: line_no,
                kind,
            });
        }
        line_no += 1;
    }
    found
}

/// The text without its lines that hold a likely secret. A private key goes as a whole.
pub fn hide(text: &str) -> String {
    let mut in_key = false;
    let mut kept = String::with_capacity(text.len());
    for line in text.lines() {
        let found = classify(line);
        in_key |= found == Some("private key");
        if in_key || found.is_some() {
            kept += "(a line with a likely secret was here)";
            in_key &= !line.contains("-----END");
        } else {
            kept += line;
        }
        kept.push('\n');
    }
    kept
}

/// The line that opens a hunk: `@@ -1,2 +3,4 @@ fn name()`.
fn hunk(raw: &str) -> Option<(usize, usize, usize)> {
    let (ranges, _) = raw.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let count = |r: &str| r.split_once(',').map_or(Some(1), |(_, n)| n.parse().ok());
    Some((
        new.split(',').next()?.parse().ok()?,
        count(old)?,
        count(new)?,
    ))
}

fn classify(line: &str) -> Option<&'static str> {
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY-----") {
        return Some("private key");
    }
    // `<` and `$` stay in the word, because around a key they mean a placeholder.
    if line
        .split(|c: char| !c.is_ascii_alphanumeric() && !"-_<>$".contains(c))
        .any(provider_key)
    {
        return Some("provider key");
    }
    secret_value(line).then_some("secret value")
}

fn provider_key(word: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "AKIA",
        "AIza",
    ];
    let min = if word.starts_with("AKIA") { 20 } else { 24 };
    word.len() >= min && PREFIXES.iter().any(|p| word.starts_with(p)) && !placeholder(word)
}

fn secret_value(line: &str) -> bool {
    let mut at = 0;
    while let Some(rel) = line[at..].find(['"', '\'']) {
        let open = at + rel;
        let quote = line.as_bytes()[open] as char;
        // Each quote may open a value: one before it may be an apostrophe or the end of a text.
        at = open + 1;
        let Some(end) = line[at..].find(quote) else {
            continue;
        };
        let value = &line[open + 1..open + 1 + end];
        if value.len() >= 20
            && !value.chars().any(char::is_whitespace)
            && value.chars().any(|c| c.is_ascii_alphabetic())
            && value.chars().any(|c| c.is_ascii_digit())
            && !placeholder(value)
            && names_a_secret(&line[..open])
        {
            return true;
        }
    }
    false
}

/// Whether the name that gets the value after `before` speaks of a secret. Only the part since
/// the last end of an expression belongs to it: `let api_key: &str = ` or `"api-key": `.
fn names_a_secret(before: &str) -> bool {
    const NAMES: [&str; 4] = ["password", "secret", "token", "apikey"];
    let trimmed = before.trim_end();
    let own = trimmed
        .rsplit_once([';', ',', '{'])
        .map_or(trimmed, |(_, own)| own);
    let Some((name, _)) = own.rsplit_once(['=', ':']) else {
        return false;
    };
    let name: String = (name.chars())
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    NAMES.iter().any(|n| name.contains(n))
}

fn placeholder(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["example", "your-", "xxxx"]
        .iter()
        .any(|p| lower.contains(p))
        || text.contains('<')
        || text.contains("${")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each value is put together from two parts, so no complete key stands here.
    const PEM_A: &str = "-----BEGIN RSA ";
    const PEM_B: &str = "PRIVATE KEY-----";
    const SK_A: &str = "sk-";
    const SK_B: &str = "a1b2c3d4e5f6g7h8j9k0l1m2n3";
    const VAL_A: &str = "Ab12Cd34";
    const VAL_B: &str = "Ef56Gh78Ij90Kl";

    fn patch(path: &str, hunks: &[(&str, &[&str])]) -> String {
        let mut out = format!("+++ b/{path}\n");
        for (hunk, lines) in hunks {
            out.push_str(&format!("@@ {hunk} @@\n{}\n", lines.join("\n")));
        }
        out
    }

    #[test]
    fn finds_each_kind_on_added_lines() {
        let p = patch(
            "src/app.rs",
            &[(
                "-0,0 +1,3",
                &[
                    &format!("+{PEM_A}{PEM_B}"),
                    &format!("+let key = \"{SK_A}{SK_B}\";"),
                    &format!("+let api_key = \"{VAL_A}{VAL_B}\";"),
                ],
            )],
        );
        assert_eq!(
            find(&p),
            vec![
                Leak {
                    file: "src/app.rs".into(),
                    line: 1,
                    kind: "private key"
                },
                Leak {
                    file: "src/app.rs".into(),
                    line: 2,
                    kind: "provider key"
                },
                Leak {
                    file: "src/app.rs".into(),
                    line: 3,
                    kind: "secret value"
                },
            ]
        );
    }

    #[test]
    fn a_value_belongs_to_its_own_name_in_every_spelling() {
        let value = format!("{VAL_A}{VAL_B}");
        let kind = |line: String| classify(&line);
        for name in [
            "const apiKey =",
            "\"api-key\":",
            "let api_key: &str =",
            "TOKEN =",
        ] {
            assert_eq!(
                kind(format!("{name} \"{value}\"")),
                Some("secret value"),
                "{name}"
            );
        }
        assert_eq!(
            kind(format!("let api_key = \"short\"; let label = \"{value}\";")),
            None
        );
        assert_eq!(kind(format!("let label = \"{value}\"; // no token")), None);
        let apostrophe = format!("// don't: let api_key = \"{value}\"; isn't it");
        assert_eq!(kind(apostrophe), Some("secret value"));
        assert_eq!(
            kind(format!("<pre>{PEM_A}{PEM_B}</pre>")),
            Some("private key")
        );
        let compared = format!("let ok = a < b; let k = \"{SK_A}{SK_B}\";");
        assert_eq!(kind(compared), Some("provider key"));
        assert_eq!(kind(format!("key: <{SK_A}{SK_B}>")), None);
        let p = patch(
            "b/config.rs",
            &[("-0,0 +1,1", &[&format!("+{PEM_A}{PEM_B}")])],
        );
        assert_eq!(find(&p)[0].file, "b/config.rs");
    }

    #[test]
    fn ignores_removed_and_unchanged_lines() {
        let p = patch(
            "src/lib.rs",
            &[(
                "-1,3 +1,2",
                &[
                    &format!("-{PEM_A}{PEM_B}"),
                    &format!(" let token = \"{VAL_A}{VAL_B}\";"),
                    "+let safe = 1;",
                    &format!("-let key = \"{SK_A}{SK_B}\";"),
                ],
            )],
        );
        assert!(find(&p).is_empty());
    }

    #[test]
    fn counts_line_numbers_in_the_second_hunk() {
        let p = patch(
            "src/main.rs",
            &[
                ("-1,1 +1,2", &[" fn main() {{", "+    let a = 1;"]),
                (
                    "-8,2 +10,3",
                    &[
                        " fn more() {{",
                        &format!("+    let key = \"{SK_A}{SK_B}\";"),
                        " }}",
                    ],
                ),
            ],
        );
        assert_eq!(
            find(&p),
            vec![Leak {
                file: "src/main.rs".into(),
                line: 11,
                kind: "provider key"
            },]
        );
    }

    #[test]
    fn skips_placeholder_texts() {
        let p = patch(
            "src/ex.rs",
            &[(
                "-0,0 +1,6",
                &[
                    &format!("+let a = \"{SK_A}example{SK_B}\";"),
                    &format!("+let b = \"{SK_A}your-{SK_B}\";"),
                    &format!("+let c = \"{SK_A}xxxx{SK_B}\";"),
                    &format!("+let d = \"<{SK_A}{SK_B}>\";"),
                    &format!("+let api_key = \"${{{VAL_A}{VAL_B}}}\";"),
                    &format!("+let password = \"example-{VAL_A}{VAL_B}\";"),
                ],
            )],
        );
        assert!(find(&p).is_empty());
    }

    #[test]
    fn hides_a_whole_private_key_and_keeps_the_rest() {
        let (begin, end) = ("-----BEGIN", "PRIVATE KEY-----");
        let text = format!("one\n{begin} {end}\nabc\n-----END {end}\ntwo\n");
        let hidden = hide(&text);
        assert!(hidden.starts_with("one\n") && hidden.ends_with("\ntwo\n"));
        assert!(
            !hidden.contains("abc") && !hidden.contains("KEY"),
            "{hidden}"
        );
        assert_eq!(hidden.lines().count(), 5);
        assert_eq!(hide("one\ntwo\n"), "one\ntwo\n");
    }

    #[test]
    fn ordinary_change_has_no_findings() {
        let p = patch(
            "src/lib.rs",
            &[(
                "-3,3 +3,4",
                &[
                    " pub fn add(a: i32, b: i32) -> i32 {",
                    "+    let sum = a + b;",
                    "     sum",
                    " }",
                ],
            )],
        );
        assert!(find(&p).is_empty());
    }
}
