//! The house vocabulary for `NOETL_*` booleans (noetl/server#473, follow-up F3).
//!
//! **The single implementation.** The server's `env_flag::parse` re-exports
//! [`parse`] from here, so the server's operational flags and the core's
//! code-admission gates read one vocabulary. Pure: no environment, no logging,
//! no allocation beyond the lowercase copy; builds for `wasm32-unknown-unknown`.
//!
//! * TRUTHY `1|true|yes|on`, FALSY `0|false|no|off`,
//! * after [`str::trim`] (Unicode `White_Space`) and an **ASCII** case fold,
//! * anything else (empty, `enabled`, `y`, fullwidth `ｔｒｕｅ`, …) is `None`.
//!
//! [`enabled`] is the fail-closed reading the core gates use: only a truthy
//! value turns a gate on. There is no WARN on an unrecognised value here (the
//! core makes no logging assumptions); an unknown value is simply off.

/// The house vocabulary. `None` for anything unrecognised, including empty.
pub fn parse(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Fail closed: unset (or non-UTF-8, which `std::env::var(..).ok()` turns into
/// `None`), falsy and unrecognised are all `false`; only truthy is `true`.
pub fn enabled(raw: Option<&str>) -> bool {
    raw.and_then(parse).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    //! Old-vs-new evidence for the three core gates moved to the house
    //! vocabulary by F3. The old reads are copied **verbatim** as frozen
    //! oracles. For every input of the corpus (vocabulary words plus `enabled`,
    //! in every ASCII case permutation, with every (leading, trailing) pad from
    //! the 25 Unicode `White_Space` code points and 3 non-whitespace invisibles,
    //! plus case traps and fullwidth forms, plus unset):
    //!
    //! 1. no gate turns off for an input that used to enable it (old ⇒ new);
    //! 2. the inputs that newly enable are exactly the truthy spellings the old
    //!    read refused, and nothing else (no falsy, unknown or unset input opens
    //!    a gate);
    //! 3. their number is pinned, so a corpus or vocabulary change is noticed.

    use super::{enabled, parse};
    use crate::chain_cert::fold_skip_from_raw;
    use crate::playbook::{ToolKindGates, TOOL_KIND_AGENT_ENV, TOOL_KIND_MCP_ENV};
    use std::collections::BTreeSet;

    // ---- Frozen oracles (verbatim from main added5b8) -------------------------

    /// `ToolKindGates::from_lookup`, both gates: strict `== "true"`.
    fn oracle_tool_kind(raw: Option<&str>) -> bool {
        raw == Some("true")
    }

    /// `chain_cert::fold_skip_enabled`: exact `1|true|on`.
    fn oracle_chain_cert(raw: Option<&str>) -> bool {
        matches!(raw, Some("1") | Some("true") | Some("on"))
    }

    // ---- The sites under test ---------------------------------------------------

    /// One gate of `ToolKindGates::from_lookup`, with only `var` set to `raw`.
    /// Also asserts the other gate stays closed (the gates are independent).
    fn tool_kind_site(var: &str, raw: Option<&str>) -> bool {
        let g = ToolKindGates::from_lookup(|k| {
            if k == var {
                raw.map(str::to_string)
            } else {
                None
            }
        });
        if var == TOOL_KIND_MCP_ENV {
            assert!(!g.agent, "setting {var} opened the agent gate");
            g.mcp
        } else {
            assert!(!g.mcp, "setting {var} opened the mcp gate");
            g.agent
        }
    }

    // ---- Corpus -----------------------------------------------------------------

    const WHITE_SPACE: [char; 25] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{0085}',
        '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}',
        '\u{2029}', '\u{202F}', '\u{205F}', '\u{3000}',
    ];
    /// Invisible, but not `White_Space`: `trim` keeps them, so they never parse.
    const INVISIBLE: [char; 3] = ['\u{200B}', '\u{FEFF}', '\u{180E}'];
    const TRUTHY: [&str; 4] = ["1", "true", "yes", "on"];
    const WORDS: [&str; 9] = [
        "1", "true", "yes", "on", "0", "false", "no", "off", "enabled",
    ];
    /// Case traps and look-alikes; every one is off before and after.
    const TRAPS: [&str; 16] = [
        "",
        "  ",
        "y",
        "t",
        "2",
        "disabled",
        "ｔｒｕｅ",
        "ＴＲＵＥ",
        "ｏｎ",
        "yeſ",
        "\u{0130}",
        "\u{0131}",
        "\u{212A}",
        "tru\u{0130}",
        "o\u{0131}",
        "true\u{0000}",
    ];

    /// Pads `trim` removes: none, or one `White_Space` code point.
    fn trimmed_pads() -> Vec<String> {
        std::iter::once(String::new())
            .chain(WHITE_SPACE.iter().map(|c| c.to_string()))
            .collect()
    }

    fn all_pads() -> Vec<String> {
        let mut p = trimmed_pads();
        p.extend(INVISIBLE.iter().map(|c| c.to_string()));
        p
    }

    fn case_permutations(word: &str) -> Vec<String> {
        let chars: Vec<char> = word.chars().collect();
        let letters: Vec<usize> = (0..chars.len())
            .filter(|&i| chars[i].is_ascii_alphabetic())
            .collect();
        (0u32..1 << letters.len())
            .map(|mask| {
                let mut c = chars.clone();
                for (bit, &i) in letters.iter().enumerate() {
                    if mask & (1 << bit) != 0 {
                        c[i] = c[i].to_ascii_uppercase();
                    }
                }
                c.into_iter().collect()
            })
            .collect()
    }

    fn padded(words: &[&str], pads: &[String]) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for w in words {
            for cased in case_permutations(w) {
                for lead in pads {
                    for trail in pads {
                        out.insert(format!("{lead}{cased}{trail}"));
                    }
                }
            }
        }
        out
    }

    fn corpus() -> BTreeSet<String> {
        let mut c = padded(&WORDS, &all_pads());
        c.extend(TRAPS.iter().map(|t| t.to_string()));
        c
    }

    /// Independently stated: every ASCII case permutation of a truthy word, with
    /// a `trim`-removable pad (or none) on each side. 29 spellings × 26 × 26.
    fn truthy_spellings() -> BTreeSet<String> {
        padded(&TRUTHY, &trimmed_pads())
    }

    // ---- The comparison ---------------------------------------------------------

    /// Run one gate over the corpus; return the inputs that newly enable it.
    fn compare(
        name: &str,
        site: impl Fn(Option<&str>) -> bool,
        old: fn(Option<&str>) -> bool,
    ) -> BTreeSet<String> {
        // Unset (and non-UTF-8, which every site reads as `None`): off, before and after.
        assert!(!old(None) && !site(None), "{name}: unset must be off");

        let mut newly = BTreeSet::new();
        for raw in corpus() {
            let (was, now) = (old(Some(raw.as_str())), site(Some(raw.as_str())));
            assert!(
                !was || now,
                "{name}: {raw:?} used to enable and no longer does"
            );
            assert_eq!(
                now,
                enabled(Some(raw.as_str())),
                "{name}: site != env_flag::enabled on {raw:?}"
            );
            if now && !was {
                newly.insert(raw);
            }
        }
        newly
    }

    fn expect_newly(old: fn(Option<&str>) -> bool) -> BTreeSet<String> {
        truthy_spellings()
            .into_iter()
            .filter(|s| !old(Some(s.as_str())))
            .collect()
    }

    /// Truth table, `NOETL_TOOL_KIND_MCP` and `NOETL_TOOL_KIND_AGENT`:
    ///
    /// | value                                   | old (`== "true"`) | new  |
    /// |-----------------------------------------|-------------------|------|
    /// | unset / non-UTF-8                       | off               | off  |
    /// | `true`                                  | ON                | ON   |
    /// | `1`, `yes`, `on`, `TRUE`, ` true `, …   | off               | ON   |
    /// | `0`/`false`/`no`/`off` (any case/pad)   | off               | off  |
    /// | `enabled`, `y`, `ｔｒｕｅ`, empty, other  | off               | off  |
    #[test]
    fn tool_kind_gates_only_gain_truthy_spellings() {
        for var in [TOOL_KIND_MCP_ENV, TOOL_KIND_AGENT_ENV] {
            let newly = compare(var, |raw| tool_kind_site(var, raw), oracle_tool_kind);
            assert_eq!(newly, expect_newly(oracle_tool_kind), "{var}");
            // 29 cased truthy spellings × 26 × 26 pads, minus bare `true`.
            assert_eq!(newly.len(), 29 * 26 * 26 - 1, "{var}");
        }
    }

    /// Truth table, `NOETL_CHAIN_CERT`:
    ///
    /// | value                                   | old (exact `1\|true\|on`) | new |
    /// |-----------------------------------------|---------------------------|-----|
    /// | unset / non-UTF-8                       | off                       | off |
    /// | `1`, `true`, `on`                       | ON                        | ON  |
    /// | `yes`, `TRUE`, `On`, ` 1 `, …           | off                       | ON  |
    /// | `0`/`false`/`no`/`off` (any case/pad)   | off                       | off |
    /// | `enabled`, `y`, `ｔｒｕｅ`, empty, other  | off                       | off |
    #[test]
    fn chain_cert_only_gains_truthy_spellings() {
        let newly = compare("NOETL_CHAIN_CERT", fold_skip_from_raw, oracle_chain_cert);
        assert_eq!(newly, expect_newly(oracle_chain_cert));
        // 29 cased truthy spellings × 26 × 26 pads, minus bare `1`, `true`, `on`.
        assert_eq!(newly.len(), 29 * 26 * 26 - 3);
    }

    /// The bare (unpadded) spellings that newly enable, listed.
    #[test]
    fn newly_enabling_bare_spellings_are_listed() {
        let bare = |old: fn(Option<&str>) -> bool| -> BTreeSet<String> {
            padded(&TRUTHY, &[String::new()])
                .into_iter()
                .filter(|s| !old(Some(s.as_str())))
                .collect()
        };
        // Every ASCII case form of `on`, `true` and `yes` except bare `on`/`true`.
        let chain: BTreeSet<String> = "ON On oN \
             TRUE TRUe TRuE TRue TrUE TrUe TruE True tRUE tRUe tRuE tRue trUE trUe truE \
             yes yeS yEs yES Yes YeS YEs YES"
            .split_whitespace()
            .map(str::to_string)
            .collect();
        assert_eq!(chain.len(), 26);
        assert_eq!(bare(oracle_chain_cert), chain);
        let mut tool = chain;
        tool.extend(["1", "on"].map(str::to_string));
        assert_eq!(bare(oracle_tool_kind), tool);
    }

    #[test]
    fn vocabulary() {
        for t in ["1", "true", "yes", "on", " TRUE ", "On", "\u{3000}yes\u{2029}"] {
            assert_eq!(parse(t), Some(true), "{t:?}");
        }
        for f in ["0", "false", "no", "off", "\tOFF\n"] {
            assert_eq!(parse(f), Some(false), "{f:?}");
        }
        for u in TRAPS.iter().chain(&["enabled", "\u{200B}true", "true\u{FEFF}"]) {
            assert_eq!(parse(u), None, "{u:?}");
            assert!(!enabled(Some(*u)), "{u:?}");
        }
        assert!(!enabled(None));
        assert!(!enabled(Some("off")));
    }
}
