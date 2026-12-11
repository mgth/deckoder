//! The current language is process-wide: no test here changes it, or it would
//! decide what every other test of the binary reads. They read the catalogues.

use super::*;
use std::collections::BTreeSet;
use std::path::Path;

fn placeholders(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else { break };
        out.insert(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    out
}

#[test]
fn catalogs_have_the_keys_and_placeholders_of_english() {
    let cats = catalogs();
    let en = &cats[0];
    for (lang, cat) in LANGUAGES.iter().zip(cats) {
        let missing: Vec<_> = en.keys().filter(|k| !cat.contains_key(*k)).collect();
        let extra: Vec<_> = cat.keys().filter(|k| !en.contains_key(*k)).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{}: missing {missing:?}, extra {extra:?}",
            lang.tag
        );
        for (k, v) in cat {
            assert!(!v.trim().is_empty(), "{}: \"{k}\" is empty", lang.tag);
            assert_eq!(
                placeholders(v),
                placeholders(en[k]),
                "{}: placeholders of \"{k}\"",
                lang.tag
            );
        }
    }
}

#[test]
fn catalogs_hold_only_strings() {
    for (lang, src) in LANGUAGES.iter().zip(SOURCES) {
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(src).unwrap();
        let odd: Vec<_> = map.iter().filter(|(_, v)| !v.is_string()).collect();
        assert!(odd.is_empty(), "{}: not strings {odd:?}", lang.tag);
    }
}

/// A token of Rust source, as far as finding macro calls needs.
#[derive(Debug, PartialEq)]
enum Tok {
    Ident(String),
    Punct(char),
    Str(String),
}

/// Splits Rust source into tokens, comments (nested ones too) left out and
/// literals kept whole: a `tr!("…")` inside a comment or a string is not a call.
fn tokens(src: &str) -> Vec<Tok> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    // A string body from `i` (just after its opening quote) to the quote
    // followed by `hashes` hash signs; escapes only in a non-raw string.
    let string = |i: &mut usize, hashes: usize, raw: bool| {
        let start = *i;
        while *i < c.len() {
            if !raw && c[*i] == '\\' {
                *i += 2;
                continue;
            }
            if c[*i] == '"' && (1..=hashes).all(|h| c.get(*i + h) == Some(&'#')) {
                let body: String = c[start..*i].iter().collect();
                *i += 1 + hashes;
                return body;
            }
            *i += 1;
        }
        c[start..].iter().collect()
    };
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && next == Some('/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && next == Some('*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if ch == '"' {
            i += 1;
            out.push(Tok::Str(string(&mut i, 0, false)));
        } else if ch == '\'' {
            // A character literal ('a', '\n', '"'), else a lifetime ('a).
            if next == Some('\\') {
                i += 2;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                out.push(Tok::Punct('\''));
                i += 1;
            }
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                i += 1;
            }
            let word: String = c[start..i].iter().collect();
            let after = c.get(i).copied();
            match (word.as_str(), after) {
                ("r" | "br" | "cr", Some('"' | '#')) => {
                    let mut hashes = 0;
                    while c.get(i) == Some(&'#') {
                        hashes += 1;
                        i += 1;
                    }
                    if c.get(i) == Some(&'"') {
                        i += 1;
                        out.push(Tok::Str(string(&mut i, hashes, true)));
                    } else {
                        // `r#ident`: a raw identifier.
                        out.push(Tok::Ident(word));
                    }
                }
                ("b" | "c", Some('"')) => {
                    i += 1;
                    out.push(Tok::Str(string(&mut i, 0, false)));
                }
                ("b", Some('\'')) => {
                    i += 1;
                    while i < c.len() && c[i] != '\'' {
                        i += if c[i] == '\\' { 2 } else { 1 };
                    }
                    i += 1;
                }
                _ => out.push(Tok::Ident(word)),
            }
        } else {
            out.push(Tok::Punct(ch));
            i += 1;
        }
    }
    out
}

/// Keys of the `tr!` and `msg!` calls of `src`, whatever their delimiters.
fn keys_in(src: &str) -> Vec<String> {
    let t = tokens(src);
    t.windows(4)
        .filter_map(|w| match w {
            [
                Tok::Ident(name),
                Tok::Punct('!'),
                Tok::Punct('(' | '[' | '{'),
                Tok::Str(key),
            ] if name == "tr" || name == "msg" => Some(key.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn keys_are_found_in_calls_only() {
    let src = r##"
        use deckoder_i18n::{msg, tr};
        // tr!("line.comment")
        /* tr!("block.comment") /* nested */ tr!("still.comment") */
        let s = "tr!(\"in.string\")";
        let r = r#"tr!("in.raw")"#;
        let q = '"'; let e = '\''; fn f<'a>(x: &'a str) {}
        include_str!("not.a.key");
        tr!("paren");
        tr! { "brace" };
        tr!["bracket"];
        msg!(
            "message",
            n = 1
        );
        deckoder_i18n::tr!("path");
    "##;
    assert_eq!(
        keys_in(src),
        ["paren", "brace", "bracket", "message", "path"]
    );
}

/// Keys cited by `tr!` and `msg!` in the workspace's code.
fn used_keys() -> BTreeSet<String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut keys = BTreeSet::new();
    let mut stack = vec![crates.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                if !p.ends_with("target") {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|e| e == "rs")
                && !p.starts_with(crates.join("deckoder-i18n"))
            {
                keys.extend(keys_in(&std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    keys
}

#[test]
fn every_used_key_exists_and_every_key_is_used() {
    let en = &catalogs()[0];
    let used = used_keys();
    let missing: Vec<_> = used
        .iter()
        .filter(|k| !en.contains_key(k.as_str()))
        .collect();
    assert!(missing.is_empty(), "keys missing from en.json: {missing:?}");
    let unused: Vec<_> = en.keys().filter(|k| !used.contains(**k)).collect();
    assert!(unused.is_empty(), "keys no code cites: {unused:?}");
}

#[test]
fn resolve_by_primary_subtag() {
    let r = |t| resolve(t).map(|l| l.tag);
    assert_eq!(r("fr"), Some("fr"));
    assert_eq!(r("fr-CA"), Some("fr"));
    assert_eq!(r("fr_FR.UTF-8"), Some("fr"));
    assert_eq!(r("fr_BE@euro"), Some("fr"));
    assert_eq!(r("en_US.UTF-8"), Some("en"));
    assert_eq!(r("ru-RU"), None);
    assert_eq!(r("C"), None);
    assert_eq!(r("POSIX"), None);
    assert_eq!(r("C.UTF-8"), None);
    assert_eq!(r(""), None);
}

#[test]
fn first_supported_candidate_wins() {
    let pick = |tags: &[&str]| first_supported(tags.iter().map(|t| t.to_string())).tag;
    // LANGUAGE=ru:fr with LANG=en_US: Russian has no catalogue, French has.
    assert_eq!(pick(&["ru", "fr", "en_US.UTF-8"]), "fr");
    assert_eq!(pick(&["C", "fr_FR.UTF-8"]), "fr");
    assert_eq!(pick(&["ru", "ja"]), "en");
    assert_eq!(pick(&[]), "en");
}

#[test]
fn by_tag_is_exact() {
    assert_eq!(by_tag("fr").map(|l| l.tag), Some("fr"));
    assert_eq!(by_tag(" fr\n").map(|l| l.tag), Some("fr"));
    assert_eq!(by_tag("fr-CA"), None);
}

#[test]
fn missing_key_reads_as_itself() {
    assert_eq!(tr("no.such.key"), "no.such.key");
}

#[test]
fn fill_named_parameters() {
    assert_eq!(fill("{a} × {b} px", &[("a", &3), ("b", &"4")]), "3 × 4 px");
    assert_eq!(fill("{a} {a}", &[("a", &1)]), "1 1");
}

#[test]
fn fill_copies_values_as_they_are() {
    let name: &dyn std::fmt::Display = &"Touches {count}";
    assert_eq!(
        fill(
            "layers/{name}.luau: {count}",
            &[("name", name), ("count", &3)]
        ),
        "layers/Touches {count}.luau: 3"
    );
    assert_eq!(fill("{unknown} { lone", &[]), "{unknown} { lone");
}

fn index(tag: &str) -> usize {
    LANGUAGES.iter().position(|l| l.tag == tag).unwrap()
}

#[test]
fn message_is_translated_when_shown() {
    let m = msg!("status.key_copied", pos = "1,1");
    assert_eq!(m.text_at(index("en")), "Key 1,1 copied");
    assert_eq!(m.text_at(index("fr")), "Touche 1,1 copiée");
    // Arguments that are messages follow the language too.
    let names = Message::join(vec![msg!("common.quoted", name = "Gen")], ", ".into());
    let m = msg!("status.rename_generated_refs", layers = names, old = "Dev");
    assert_eq!(
        m.text_at(index("en")),
        "generated layers “Gen” still name “Dev”: edit their script"
    );
    assert_eq!(
        m.text_at(index("fr")),
        "les calques générés « Gen » désignent encore « Dev » : modifiez leur script"
    );
    let notes = Message::join(vec![m.clone(), m], msg!("common.note_separator"));
    assert!(notes.text_at(index("fr")).contains("script ; les"));
    // A value is not read again for parameters.
    let m = msg!("layers.generated_tip", name = "Touches {name}");
    assert_eq!(
        m.text_at(index("en")),
        "Keys produced by layers/Touches {name}.luau"
    );
    assert_eq!(Message::from("as is").text_at(index("fr")), "as is");
}

#[test]
fn desktop_language_from_plasma_settings() {
    let user = tempfile::tempdir().unwrap();
    let system = tempfile::tempdir().unwrap();
    // Most specific first, as kde_files gives them.
    let files = [
        user.path().join("plasma-localerc"),
        system.path().join("plasma-localerc"),
    ];
    let write = |i: usize, text: &str| std::fs::write(&files[i], text).unwrap();
    let langs = || desktop_languages(&files);
    // LANG=C.UTF-8 and nothing else in the environment: KDE's choice wins.
    let pick = || {
        let candidates = ["C.UTF-8".to_owned()].into_iter().chain(langs());
        first_supported(candidates).tag
    };
    assert!(langs().is_empty());
    assert_eq!(pick(), "en");

    // Only the region, in the user's file.
    write(0, "[Formats]\nLANG=fr_FR.UTF-8\n");
    assert_eq!(langs(), ["fr_FR.UTF-8"]);
    assert_eq!(pick(), "fr");

    // The system's translations come before the user's region.
    write(0, "[Formats]\nLANG=en_US.UTF-8\n");
    write(1, "[Translations]\nLANGUAGE=fr:en\n");
    assert_eq!(langs(), ["fr", "en", "en_US.UTF-8"]);
    assert_eq!(pick(), "fr");

    // The user's file overrides the system's...
    write(0, "[Translations]\nLANGUAGE=en_US\n");
    assert_eq!(langs(), ["en_US"]);
    // ...unless the system locks the group, the entry or the whole file.
    for locked in [
        "[Translations][$i]\nLANGUAGE=fr:en\n",
        "[Translations]\nLANGUAGE[$i]=fr:en\n",
        "[$i]\n[Translations]\nLANGUAGE=fr:en\n",
    ] {
        write(1, locked);
        assert_eq!(langs(), ["fr", "en"], "{locked}");
        assert_eq!(pick(), "fr", "{locked}");
    }
    // A locked entry keeps its first value, in its own file too.
    for first_wins in [
        "[Translations][$i]\nLANGUAGE=fr\nLANGUAGE=de\n",
        "[Translations]\nLANGUAGE[$i]=fr\nLANGUAGE=de\n",
        "[$i]\n[Translations]\nLANGUAGE=fr\nLANGUAGE=de\n",
    ] {
        write(1, first_wins);
        assert_eq!(langs(), ["fr"], "{first_wins}");
    }
    // A group locked further down still closes it to the files above.
    write(1, "[Translations]\nLANGUAGE=fr\n[Translations][$i]\nX=1\n");
    assert_eq!(langs(), ["fr"]);

    // An empty or deleted entry masks the files below: the user's French
    // region decides, not the system's English.
    write(1, "[Translations]\nLANGUAGE=en\n");
    for masked in [
        "[Translations]\nLANGUAGE=\n[Formats]\nLANG=fr_FR.UTF-8\n",
        "[Translations]\nLANGUAGE[$d]\n[Formats]\nLANG=fr_FR.UTF-8\n",
    ] {
        write(0, masked);
        assert_eq!(langs(), ["fr_FR.UTF-8"], "{masked}");
        assert_eq!(pick(), "fr", "{masked}");
    }

    // Unlocked, the last entry of a file wins; an entry for one locale is not
    // the key's.
    write(
        0,
        "[Translations]\nLANGUAGE=de\nLANGUAGE[fr]=en\nLANGUAGE=fr\n",
    );
    assert_eq!(langs(), ["fr"]);
    // A key locked by the user holds against the rest of the user's file.
    write(
        0,
        "[Translations]\nLANGUAGE[$i]=de\n[Translations]\nLANGUAGE=fr\n",
    );
    assert_eq!(langs(), ["de"]);
    write(0, "[Translations]\nLANGUAGE[fr]=fr\n");
    assert_eq!(langs(), ["en"]);
}

#[test]
fn config_home_must_be_absolute() {
    let os = |s: &str| Some(std::ffi::OsString::from(s));
    let home = |s: &str| Some(std::path::PathBuf::from(s));
    assert_eq!(config_home_from(os("/x"), os("/h")), home("/x"));
    assert_eq!(config_home_from(os(""), os("/h")), home("/h/.config"));
    assert_eq!(config_home_from(os("rel"), os("/h")), home("/h/.config"));
    assert_eq!(config_home_from(None, os("/h")), home("/h/.config"));
    assert_eq!(config_home_from(None, os("rel")), None);
    assert_eq!(config_home_from(None, None), None);
}
