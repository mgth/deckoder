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

/// Keys cited by `tr!("…")` in the workspace's code, comments left out.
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
                let text: String = std::fs::read_to_string(&p)
                    .unwrap()
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                // rustfmt may put the key on the line after `tr!(`. Not the
                // end of another macro's name (`include_str!(`).
                for (i, _) in text.match_indices("tr!(") {
                    let before = text[..i].chars().next_back();
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    if let Some(rest) = text[i + 4..].trim_start().strip_prefix('"') {
                        keys.insert(rest[..rest.find('"').unwrap()].to_owned());
                    }
                }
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
