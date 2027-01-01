//! Syntax highlighting for bash and TOML
//!
//! Provides token-to-style mappings for tree-sitter bash and TOML highlighting.

use std::sync::LazyLock;

use anstyle::{AnsiColor, Color, Style};
use regex::Regex;

// ============================================================================
// Bash Syntax Highlighting
// ============================================================================

/// Maps bash token kinds to anstyle styles
///
/// Token names come from tree-sitter-bash 0.25's highlight queries.
/// Must match the @-names in highlights.scm:
/// - "function": commands (command_name nodes)
/// - "keyword": bash keywords (if, then, for, while, do, done, etc.)
/// - "string": quoted strings
/// - "comment": hash-prefixed comments
/// - "operator": operators (&&, ||, |, $, -, etc.)
/// - "property": variables (variable_name nodes)
/// - "constant": constants/flags
/// - "number": numeric values
/// - "embedded": embedded content
#[cfg(feature = "syntax-highlighting")]
pub(super) fn bash_token_style(kind: &str) -> Option<Style> {
    // All styles include .dimmed() so highlighted tokens match the dim base text.
    // We do NOT use .bold() because bold (SGR 1) and dim (SGR 2) are mutually
    // exclusive in some terminals like Alacritty - bold would cancel dim.
    match kind {
        // Commands (npm, git, cargo, echo, cd, etc.) - dim blue
        "function" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Blue)))
                .dimmed(),
        ),

        // Keywords (if, then, for, while, do, done, etc.) - dim magenta
        "keyword" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Magenta)))
                .dimmed(),
        ),

        // Strings (quoted values) - dim green
        "string" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Green)))
                .dimmed(),
        ),

        // Operators (&&, ||, |, $, -, >, <, etc.) - dim cyan
        "operator" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Variables ($VAR, ${VAR}) - tree-sitter-bash 0.25 uses "property" not "variable"
        "property" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Numbers - dim yellow
        "number" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Constants/flags (--flag, -f) - dim cyan
        "constant" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Comments, embedded content, and everything else - no styling (will use base dim)
        _ => None,
    }
}

// ============================================================================
// TOML Syntax Highlighting
// ============================================================================

/// Formats TOML content with syntax highlighting
///
/// Returns formatted output without trailing newline (consistent with format_with_gutter
/// and format_bash_with_gutter).
pub fn format_toml(content: &str) -> String {
    let gutter = super::GUTTER;
    let dim = Style::new().dimmed();

    // Render each line with gutter and appropriate styling
    // Build lines without trailing newline - caller is responsible for element separation
    let output_lines: Vec<String> = toml_spans(content)
        .into_iter()
        .map(|spans| {
            let mut line_output = format!("{gutter} {gutter:#} ");

            for (kind, text) in spans {
                if let Some(s) = kind.and_then(toml_token_style) {
                    line_output.push_str(&format!("{s}{text}{s:#}"));
                } else {
                    // Unstyled tokens (keys, operators, whitespace) rendered dim
                    line_output.push_str(&format!("{dim}{text}{dim:#}"));
                }
            }

            line_output
        })
        .collect();

    output_lines.join("\n")
}

/// Cuts each line into parts with their kind; tabs become four blanks.
fn toml_spans(content: &str) -> Vec<Vec<(Option<&'static str>, String)>> {
    // These patterns come from `synoptic` (MIT).
    // The two quotes come first: a string is what can go over several lines.
    static MARKS: LazyLock<[(&str, Regex); 7]> = LazyLock::new(|| {
        [
            ("string", "(\")"),
            ("string", "(')"),
            ("comment", "(#.*)$"),
            ("boolean", r"\b(true|false)\b"),
            ("table", r"^(\[.*\])"),
            (
                "digit",
                r"(?:=|\[|,)\s*(0x[a-fA-F]+|0o[0-7]+|0b[0-1]+|(?:\+|-)?[0-9]+(?:\.[0-9]+)?(?:e|E)(?:\+|-)?[0-9]+|(?:\+|-)?[0-9_]+(?:\.[0-9]+)?)",
            ),
            ("keyword", r"\b(inf|nan)\b"),
        ]
        .map(|(kind, exp)| (kind, Regex::new(exp).expect("valid pattern")))
    });
    let mut quote = None;
    content
        .lines()
        .map(|line| {
            let mut marks: Vec<_> = MARKS
                .iter()
                .enumerate()
                .flat_map(|(mark, (_, exp))| {
                    exp.captures_iter(line)
                        .filter_map(move |found| Some((found.get(1)?.range(), mark)))
                })
                .collect();
            marks.sort_by_key(|(at, _)| at.start);

            let chars: Vec<char> = line.chars().collect();
            let (mut seen, mut column) = (0, 0);
            let (mut open_at, mut done) = (0, 0);
            let mut found = Vec::new();
            for (at, mark) in marks {
                if at.start < done {
                    continue;
                }
                let end = at.end;
                if mark < 2 {
                    column += line[seen..at.start]
                        .chars()
                        .map(|c| if c == '\t' { 4 } else { 1 })
                        .sum::<usize>();
                    seen = at.start;
                    // Looked up at the column with wide tabs, as the colours always were.
                    let backslashes = chars.get(..column).map_or(0, |before| {
                        before.iter().rev().take_while(|c| **c == '\\').count()
                    });
                    if backslashes % 2 == 1 {
                        continue;
                    }
                    match quote {
                        None => (quote, open_at) = (Some(mark), at.start),
                        Some(open) if open == mark => {
                            found.push((open_at..end, "string"));
                            quote = None;
                        }
                        Some(_) => continue,
                    }
                } else if quote.is_none() {
                    found.push((at, MARKS[mark].0));
                } else {
                    continue;
                }
                done = end;
            }
            if quote.is_some() {
                found.push((open_at..line.len(), "string"));
            }

            let mut spans = Vec::new();
            let mut at = 0;
            for (range, kind) in found {
                spans.push((None, &line[at..range.start]));
                at = range.end;
                spans.push((Some(kind), &line[range]));
            }
            spans.push((None, &line[at..]));
            spans
                .into_iter()
                .filter(|(_, text)| !text.is_empty())
                .map(|(kind, text)| (kind, text.replace('\t', "    ")))
                .collect()
        })
        .collect()
}

/// Maps TOML token kinds to anstyle styles
///
/// Token names come from `toml_spans`:
/// - "string": quoted strings
/// - "comment": hash-prefixed comments
/// - "boolean": true/false values
/// - "table": table headers [...]
/// - "digit": numeric values
fn toml_token_style(kind: &str) -> Option<Style> {
    // All styles include .dimmed() so highlighted tokens match the dim base text,
    // consistent with bash_token_style(). We do NOT use .bold() because bold (SGR 1)
    // and dim (SGR 2) are mutually exclusive in some terminals like Alacritty.
    match kind {
        // Strings (quoted values) - dim green
        "string" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Green)))
                .dimmed(),
        ),

        // Comments (hash-prefixed) - dim (no color, just subdued)
        "comment" => Some(Style::new().dimmed()),

        // Table headers [table] and [[array]] - dim cyan
        "table" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Cyan)))
                .dimmed(),
        ),

        // Booleans and numbers - dim yellow
        "boolean" | "digit" => Some(
            Style::new()
                .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
                .dimmed(),
        ),

        // Everything else (operators, punctuation, keys) - no styling (will use base dim)
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::*;

    /// Each bash token type maps to the expected color.
    #[test]
    #[cfg(feature = "syntax-highlighting")]
    fn test_bash_token_styles() {
        let cases = [
            ("function", AnsiColor::Blue),
            ("keyword", AnsiColor::Magenta),
            ("string", AnsiColor::Green),
            ("operator", AnsiColor::Cyan),
            ("constant", AnsiColor::Cyan),
            ("property", AnsiColor::Yellow),
            ("number", AnsiColor::Yellow),
        ];
        for (name, expected_color) in cases {
            let style =
                bash_token_style(name).unwrap_or_else(|| panic!("{name} should have a style"));
            assert_eq!(
                style.get_fg_color(),
                Some(Color::Ansi(expected_color)),
                "{name} should be {expected_color:?}"
            );
        }
        // Unknown/unstyled tokens return None
        assert!(bash_token_style("unknown").is_none());
        assert!(bash_token_style("comment").is_none());
        assert!(bash_token_style("embedded").is_none());
    }

    /// Each TOML token type maps to the expected color.
    #[test]
    fn test_toml_token_styles() {
        let cases = [
            ("string", AnsiColor::Green),
            ("table", AnsiColor::Cyan),
            ("boolean", AnsiColor::Yellow),
            ("digit", AnsiColor::Yellow),
        ];
        for (name, expected_color) in cases {
            let style =
                toml_token_style(name).unwrap_or_else(|| panic!("{name} should have a style"));
            assert_eq!(
                style.get_fg_color(),
                Some(Color::Ansi(expected_color)),
                "{name} should be {expected_color:?}"
            );
        }
        // Comments have a style but no specific color (dimmed)
        assert!(toml_token_style("comment").is_some());
        // Unknown tokens return None
        assert!(toml_token_style("unknown").is_none());
        assert!(toml_token_style("key").is_none());
        assert!(toml_token_style("operator").is_none());
    }

    /// format_toml produces highlighted, guttered output for various inputs.
    #[test]
    fn test_format_toml() {
        assert_snapshot!(format_toml("[section]\nkey = \"value\""), @r#"
        [107m [0m [2m[36m[section][0m
        [107m [0m [2mkey = [0m[2m[32m"value"[0m
        "#);
        assert_snapshot!(
            format_toml("[table]\nkey1 = \"value1\"\nkey2 = 42\n# comment\nkey3 = false"),
            @r#"
        [107m [0m [2m[36m[table][0m
        [107m [0m [2mkey1 = [0m[2m[32m"value1"[0m
        [107m [0m [2mkey2 = [0m[2m[33m42[0m
        [107m [0m [2m# comment[0m
        [107m [0m [2mkey3 = [0m[2m[33mfalse[0m
        "#
        );
        assert_snapshot!(format_toml(""), @"");
    }

    /// format_toml handles both styled tokens (string, table) and unstyled text.
    #[test]
    fn test_format_toml_has_styled_and_unstyled_text() {
        let content = "key = \"value\"";

        let mut has_styled = false;
        let mut has_unstyled = false;
        for (kind, _) in toml_spans(content).into_iter().flatten() {
            match kind {
                Some(kind) => {
                    if toml_token_style(kind).is_some() {
                        has_styled = true;
                    }
                }
                None => {
                    has_unstyled = true;
                }
            }
        }

        assert!(has_styled, "Should have at least one styled token");
        assert!(
            has_unstyled,
            "Should have at least one unstyled text segment"
        );
    }

    /// format_toml colours the value and leaves the key dim.
    #[test]
    fn test_format_toml_colours_the_value_and_not_the_key() {
        let out = format_toml("key = \"value\"");
        assert!(out.contains("\u{1b}[2mkey = \u{1b}[0m"), "{out:?}");
        assert!(out.contains("\u{1b}[32m\"value\"\u{1b}[0m"), "{out:?}");
    }

    /// Each line of `content` with its colours as letters: `{g}` green, `{c}` cyan,
    /// `{y}` yellow, `{d}` dim without colour; `|` marks the end of a line.
    /// Neighbours of one colour are joined: nobody sees where a token ends.
    fn toml_colours(content: &str) -> String {
        let gutter = format!("{0} {0:#} ", super::super::GUTTER);
        let mut out = String::new();
        for line in format_toml(content).split('\n') {
            let line = line.strip_prefix(&gutter).unwrap_or(line);
            let mut last = "";
            for part in line.split("\u{1b}[0m").filter(|part| !part.is_empty()) {
                let (colour, text) = [
                    ("{g}", "\u{1b}[2m\u{1b}[32m"),
                    ("{c}", "\u{1b}[2m\u{1b}[36m"),
                    ("{y}", "\u{1b}[2m\u{1b}[33m"),
                    ("{d}", "\u{1b}[2m"),
                ]
                .iter()
                .find_map(|(colour, code)| Some((*colour, part.strip_prefix(code)?)))
                .unwrap_or(("{no style}", part));
                if colour != last {
                    out.push_str(colour);
                }
                out.push_str(text);
                last = colour;
            }
            out.push_str("|\n");
        }
        out.replace('\t', "<TAB>").replace('\r', "<CR>")
    }

    #[test]
    fn format_toml_colours_tables_and_comments_the_same() {
        let content = r#"# comment
   # indented
#

[table]
[ table ]
[[list]]
[a."b.c"]
[a.'b']
[é]
[table] # comment
  [indented]
[not closed
key = [1, 2]
key = [[1], [2]]
key = ["a", 'b', true]
key = [
  "a", # one
]
key = { a = 1, b = "c" }
not [a] table"#;
        assert_snapshot!(toml_colours(content), @r#"
        {d}# comment|
        {d}   # indented|
        {d}#|
        |
        {c}[table]|
        {c}[ table ]|
        {c}[[list]]|
        {c}[a."b.c"]|
        {c}[a.'b']|
        {c}[é]|
        {c}[table]{d} # comment|
        {d}  [indented]|
        {d}[not closed|
        {d}key = [{y}1{d}, {y}2{d}]|
        {d}key = [[{y}1{d}], [{y}2{d}]]|
        {d}key = [{g}"a"{d}, {g}'b'{d}, {y}true{d}]|
        {d}key = [|
        {d}  {g}"a"{d}, # one|
        {d}]|
        {d}key = { a = {y}1{d}, b = {g}"c"{d} }|
        {d}not [a] table|
        "#);
    }

    #[test]
    fn format_toml_colours_strings_the_same() {
        let content = r##"a = ""
a = "x" # comment
a = "x # inside"
a = "x [b] 1 true"
a = "a \"b\" c"
a = "C:\\dir\\"
a = 'plain'
a = ''
a = 'x # inside'
a = 'C:\dir\'
a = "it's"
a = 'say "hi"'
"quoted key" = 1
a."b.c" = 2
a = "é 日本 🎉" # é
é = "日本"
a = "never closed # x
a = 'never closed # x"##;
        // Each line alone: an open quote colours the lines after it.
        let each_alone: String = content.lines().map(toml_colours).collect();
        assert_snapshot!(each_alone, @r#"
        {d}a = {g}""|
        {d}a = {g}"x"{d} # comment|
        {d}a = {g}"x # inside"|
        {d}a = {g}"x [b] 1 true"|
        {d}a = {g}"a \"b\" c"|
        {d}a = {g}"C:\\dir\\"|
        {d}a = {g}'plain'|
        {d}a = {g}''|
        {d}a = {g}'x # inside'|
        {d}a = {g}'C:\dir\'|
        {d}a = {g}"it's"|
        {d}a = {g}'say "hi"'|
        {g}"quoted key"{d} = {y}1|
        {d}a.{g}"b.c"{d} = {y}2|
        {d}a = {g}"é 日本 🎉"{d} # é|
        {d}é = {g}"日本"|
        {d}a = {g}"never closed # x|
        {d}a = {g}'never closed # x|
        "#);
    }

    #[test]
    fn format_toml_colours_strings_over_lines_the_same() {
        let content = r##"a = """one line""" # c
a = """
two # not a comment
[not.a.table]
 "quoted" 1 true
"""
b = 1
a = """start
end""" # c
c = '''
it's "here" # x
'''
d = true
e = """never closed
# x
f = 1"##;
        assert_snapshot!(toml_colours(content), @r#"
        {d}a = {g}"""one line"""{d} # c|
        {d}a = {g}"""|
        {g}two # not a comment|
        {g}[not.a.table]|
        {g} "{d}quoted{g}" 1 true|
        {g}"""|
        {d}b = {y}1|
        {d}a = {g}"""start|
        {g}end"""{d} # c|
        {d}c = {g}'''|
        {g}it'{d}s {g}"here"{d} # x|
        {g}'''|
        {g}d = true|
        {g}e = """never closed|
        {g}# x|
        {g}f = 1|
        "#);
    }

    #[test]
    fn format_toml_colours_lines_after_an_open_quote_the_same() {
        let cases = [
            "a = \"it's\"\nb = \"two\" # c\n\nc = 'x'\n[d]",
            "a = 'say \"hi\"'\nb = 1",
            "a = \"open\nb = \"two\"\nc = 1",
            "a = 'open\nb = 'two'\nc = 1",
        ];
        assert_snapshot!(cases.map(toml_colours).join("\n"), @r#"
        {d}a = {g}"it's"|
        {d}b = {g}"two"{d} # c|
        |
        {d}c = {g}'x'|
        {c}[d]|

        {d}a = {g}'say "hi"'|
        {d}b = {y}1|

        {d}a = {g}"open|
        {g}b = "{d}two{g}"|
        {g}c = 1|

        {d}a = {g}'open|
        {g}b = '{d}two{g}'|
        {g}c = 1|
        "#);
    }

    #[test]
    fn format_toml_colours_numbers_and_words_the_same() {
        let content = "a = 0
a = 42
a = -1
a = +1
a = 3.14
a = 1_000
a = 0xFF
a = 0b101
a = 1e10
a = -2.5E-3
a = inf
a = nan
a = 2024-02-29
a = 12:30:00.5
a = 2024-02-29T12:00:00Z
a = 2024-02-29 12:00:00+02:00
a = true
a = false
a = truely
a = True
a=1
a=true,false
true = false
key1 = 2
1 = 2
a-1 = 2
a_1b = 2
1password = 2
step.2 = 3";
        assert_snapshot!(toml_colours(content), @"
        {d}a = {y}0|
        {d}a = {y}42|
        {d}a = {y}-1|
        {d}a = {y}+1|
        {d}a = {y}3.14|
        {d}a = {y}1_000|
        {d}a = {y}0xFF|
        {d}a = {y}0b101|
        {d}a = {y}1e10|
        {d}a = {y}-2.5E-3|
        {d}a = inf|
        {d}a = nan|
        {d}a = {y}2024{d}-02-29|
        {d}a = {y}12{d}:30:00.5|
        {d}a = {y}2024{d}-02-29T12:00:00Z|
        {d}a = {y}2024{d}-02-29 12:00:00+02:00|
        {d}a = {y}true|
        {d}a = {y}false|
        {d}a = truely|
        {d}a = True|
        {d}a={y}1|
        {d}a={y}true{d},{y}false|
        {y}true{d} = {y}false|
        {d}key1 = {y}2|
        {d}1 = {y}2|
        {d}a-1 = {y}2|
        {d}a_1b = {y}2|
        {d}1password = {y}2|
        {d}step.2 = {y}3|
        ");
    }

    #[test]
    fn format_toml_keeps_blank_lines_tabs_and_line_ends_the_same() {
        let cases = [
            "\n",
            "\n\na = 1\n\n",
            "a = 1\r\nb = 2\r\n",
            "\ta = \"x\ty\"\t# c",
            "a\t=\t1",
            "  ",
            "a = 1\r",
        ];
        let got = cases.map(|case| format!("{case:?}\n{}", toml_colours(case)));
        assert_snapshot!(got.join("\n"), @r#"
        "\n"
        |

        "\n\na = 1\n\n"
        |
        |
        {d}a = {y}1|
        |

        "a = 1\r\nb = 2\r\n"
        {d}a = {y}1|
        {d}b = {y}2|

        "\ta = \"x\ty\"\t# c"
        {d}    a = {g}"x    y"{d}    # c|

        "a\t=\t1"
        {d}a    =    {y}1|

        "  "
        {d}  |

        "a = 1\r"
        {d}a = {y}1{d}<CR>|
        "#);
    }
}
