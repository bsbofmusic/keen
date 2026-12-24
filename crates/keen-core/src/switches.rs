//! Resolution of every behavioural switch into its *effective* value.
//!
//! The engine and its report share one resolution of the config, `full_blood`
//! and the per-call `--mode` and `--rerank` options.
//!
//! The rules, in order:
//!
//! 1. **`mode = lexical`** turns the vector arm off. It is a promise about the
//!    *work done*, not about the ranking: a caller asking for lexical wants a BM25F
//!    answer with no embedding call, no rerank call and no provider latency. If it
//!    silently still embedded the query, `--mode lexical` would be a ranking
//!    preference that costs money, which is the opposite of its purpose.
//! 2. **`full_blood = true`** enables available mechanisms while respecting
//!    opt-outs for reranking, query caching, off-topic lexical grounding and auto-sync.
//! 3. Otherwise each mechanism follows its own switch.
//!
//! The one thing `full_blood` cannot do is conjure a credential. A vector arm with
//! no provider, or a reranker with no key, resolves to *unavailable*, not *on*:
//! the search still answers from BM25F and reports why. "Full blood" means "use
//! everything that is actually connected", never "pretend the rest is".

use crate::config::Config;

/// Per-call retrieval mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// BM25F + vector + rerank, as configured.
    #[default]
    Hybrid,
    /// Pure BM25F: no query embedding, no rerank. For exact lookups and A/B.
    Lexical,
}

impl Mode {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hybrid" => Ok(Mode::Hybrid),
            "lexical" | "lex" | "bm25" => Ok(Mode::Lexical),
            other => anyhow::bail!(
                "unknown mode `{other}`: expected `hybrid` or `lexical`"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Hybrid => "hybrid",
            Mode::Lexical => "lexical",
        }
    }
}

/// One switch: what the file said, what actually runs, and why they differ.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SwitchState {
    pub name: &'static str,
    /// The value written in the config (or the built-in default).
    pub configured: bool,
    /// The value the engine will use for this request.
    pub effective: bool,
    /// Whether the effective value differs from the configured value.
    pub overridden: bool,
    /// `false` when the mechanism is switched on but cannot run: no provider, no
    /// key, no reranker endpoint. `effective` is `false` in that case, and the
    /// reason belongs to the caller's notes, not here.
    pub available: bool,
}

impl SwitchState {
    fn new(name: &'static str, configured: bool, available: bool, full: bool, mode_off: bool) -> Self {
        let effective = available && !mode_off && (full || configured);
        SwitchState {
            name,
            configured,
            effective,
            overridden: effective != configured,
            available,
        }
    }
}

/// The resolved switches for one request.
#[derive(Debug, Clone)]
pub struct Switches {
    pub full_blood: bool,
    pub mode: Mode,
    pub states: Vec<SwitchState>,

    pub vectors: bool,
    pub rerank: bool,
    pub margin_bypass: bool,
    pub query_cache: bool,
    pub proximity_boost: bool,
    pub autocut: bool,
    pub mmr: bool,
    pub per_document_quota: bool,
    pub dedup_adjacent: bool,
    pub identifier_split: bool,
    pub cjk_long_query_fallback: bool,
    pub off_topic_signal: bool,
    pub off_topic_lexical_grounding: bool,
    pub neighbour_readback: bool,
    pub backlink_boost: bool,
    pub query_operators: bool,
    pub synonyms: bool,
    pub auto_sync: bool,
}

impl Switches {
    /// Resolve for one request.
    ///
    /// `full_blood` overrides the config's master switch for this call only
    /// (`--full-blood` / `--no-full-blood`); `mode` overrides the vector arm.
    pub fn resolve(cfg: &Config, full_blood: Option<bool>, mode: Mode) -> Self {
        Self::resolve_for(cfg, full_blood, mode, false)
    }

    pub(crate) fn resolve_for(cfg: &Config, full_blood: Option<bool>, mode: Mode, live_probe: bool) -> Self {
        let full = full_blood.unwrap_or(cfg.search.full_blood);
        let s = &cfg.search;
        // `--mode lexical` is a per-call scope, not a config edit: it must not
        // leak into `status` or the next request.
        let lexical = mode == Mode::Lexical;
        let vec_configured = cfg.provider.kind != "none";
        let vec_available = cfg.vectors_enabled();
        let r = &cfg.reranker;
        let rerank_available = r.has_endpoint();
        let syn_available = !cfg.synonyms.groups.is_empty();

        let mut states = Vec::new();
        let mut push = |name, configured, available, mode_off: bool| {
            let st = SwitchState::new(name, configured, available, full, mode_off);
            states.push(st.clone());
            st.effective
        };

        let vectors = push("vectors", vec_configured, vec_available, lexical);
        let rerank_off = !r.enabled && !r.inherit_full_blood;
        let rerank = push("rerank", r.enabled, rerank_available, lexical || rerank_off);
        let margin_bypass = push(
            "margin_bypass",
            r.enabled && r.margin_bypass.enabled,
            rerank_available,
            !rerank || live_probe,
        );
        let query_cache = push(
            "query_cache",
            vec_configured && s.query_cache_enabled,
            vec_available,
            lexical || live_probe || !s.query_cache_enabled,
        );
        let proximity_boost = push("proximity_boost", s.proximity_boost, true, false);
        let autocut = push("autocut", s.autocut_enabled, true, false);
        // A quota of 0 means "no cap" whatever the switch says: the number is the
        // dynamic parameter and 0 is its documented off value.
        let per_document_quota = push(
            "per_document_quota",
            s.per_document_quota && s.max_per_path > 0,
            s.max_per_path > 0,
            false,
        );
        let mmr = push("mmr", s.mmr, true, false);
        let dedup_adjacent = push("adjacent_dedup", s.dedup_adjacent, true, false);
        let identifier_split = push("identifier_split", s.identifier_split, true, false);
        let cjk_long_query_fallback =
            push("cjk_long_query_fallback", s.cjk_long_query_fallback, true, false);
        // The off-topic band is read off the vector arm; without vectors there is
        // no absolute similarity to band.
        let off_topic_signal = push(
            "off_topic_signal",
            vec_configured && s.off_topic_signal && cfg.provider.off_topic.enabled,
            vec_available,
            lexical,
        );
        // Lexical grounding depends on `off_topic_signal` being active (outside
        // `--mode lexical`, where both are cleanly muted by mode rather than
        // reported as unavailable).
        let off_topic_grounding_available =
            vec_available && (full || (s.off_topic_signal && cfg.provider.off_topic.enabled));
        let off_topic_lexical_grounding = push(
            "off_topic_lexical_grounding",
            vec_configured
                && s.off_topic_signal
                && s.off_topic_lexical_grounding
                && cfg.provider.off_topic.enabled,
            off_topic_grounding_available,
            lexical || !s.off_topic_lexical_grounding,
        );
        let neighbour_readback = push("neighbour_readback", s.neighbour_readback, true, false);
        let backlink_boost = push("backlink_boost", s.backlink_boost, true, false);
        let query_operators = push("query_operators", s.query_operators, true, false);
        let synonyms = push("synonyms", cfg.synonyms.enabled && syn_available, syn_available, false);
        // `auto_sync` is a process-spawning kill switch that already defaults to
        // `true`: unlike retrieval mechanisms, `full_blood = true` must never
        // silently re-enable an explicit `auto_sync = false`.
        let auto_sync_state = SwitchState::new("auto_sync", s.auto_sync, true, false, live_probe);
        let auto_sync = auto_sync_state.effective;
        states.push(auto_sync_state);

        Switches {
            full_blood: full,
            mode,
            states,
            vectors,
            rerank,
            margin_bypass,
            query_cache,
            proximity_boost,
            autocut,
            mmr,
            per_document_quota,
            dedup_adjacent,
            identifier_split,
            cjk_long_query_fallback,
            off_topic_signal,
            off_topic_lexical_grounding,
            neighbour_readback,
            backlink_boost,
            query_operators,
            synonyms,
            auto_sync,
        }
    }

    /// An explicit request supersedes automatic reranking and the margin shortcut.
    pub(crate) fn apply_request(&mut self, rerank: Option<bool>, notes: &mut Vec<String>) {
        let mut overridden = self.overridden_names();
        let mut unavailable = self.unavailable_names();
        if let Some(enabled) = rerank {
            if !enabled && self.rerank { notes.push("rerank_disabled_by_request".into()); }
            for state in &mut self.states {
                let (switch, requested) = match state.name {
                    "rerank" => (&mut self.rerank, enabled && self.mode != Mode::Lexical),
                    "margin_bypass" => (&mut self.margin_bypass, false),
                    _ => continue,
                };
                // Only the remaining automatic choices belong to full_blood.
                overridden.retain(|&name| name != state.name);
                unavailable.retain(|&name| name != state.name);
                if requested && !state.available { unavailable.push(state.name); }
                *switch = requested && state.available;
                state.effective = *switch;
                state.overridden = state.effective != state.configured;
            }
        }
        if !overridden.is_empty() {
            notes.push(format!("full_blood_override:{}", overridden.join(",")));
        }
        if !unavailable.is_empty() {
            notes.push(format!("unavailable:{}", unavailable.join(",")));
        }
    }

    /// Switches turned on despite a configured or default off value.
    pub fn overridden_names(&self) -> Vec<&'static str> {
        self.states
            .iter()
            .filter(|s| s.overridden && s.effective)
            .map(|s| s.name)
            .collect()
    }

    /// Switches that are switched on but cannot run (no credential, no endpoint).
    pub fn unavailable_names(&self) -> Vec<&'static str> {
        self.states
            .iter()
            .filter(|s| !s.available && s.configured)
            .map(|s| s.name)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cfg(toml: &str) -> Config {
        toml::from_str(toml).expect("test config parses")
    }

    const OFFLINE: &str = "[provider]\nkind = \"none\"\n";
    const WIRED: &str = r#"
[provider]
kind = "openai-compatible"
base_url = "https://example.invalid/v1"
model = "m"
native_dims = 8

[reranker]
enabled = true
base_url = "https://example.invalid/v1"
model = "r"
"#;

    #[test]
    fn full_blood_defaults_on_and_forces_every_configured_mechanism() {
        let c = cfg(&format!("{WIRED}\n[search]\nautocut_enabled = false\nmmr = false\nproximity_boost = 0\n"));
        assert!(c.search.full_blood, "full_blood defaults to true");
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(sw.autocut, "full_blood overrides autocut_enabled = false");
        assert!(sw.mmr, "full_blood overrides mmr = false");
        assert!(sw.proximity_boost, "full_blood overrides proximity_boost = 0");
        assert!(sw.rerank && sw.vectors);
        let names = sw.overridden_names();
        assert!(names.contains(&"autocut") && names.contains(&"mmr"), "{names:?}");
    }

    #[test]
    fn full_blood_respects_cache_and_grounding_opt_outs() {
        let c = cfg(&format!(
            "{WIRED}\n[search]\nfull_blood = true\nquery_cache_enabled = false\noff_topic_lexical_grounding = false\nmmr = false\n"
        ));
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(sw.vectors && sw.off_topic_signal && sw.mmr);
        assert_eq!((sw.query_cache, sw.off_topic_lexical_grounding), (false, false));
        for name in ["query_cache", "off_topic_lexical_grounding"] {
            let state = sw.states.iter().find(|s| s.name == name).unwrap();
            assert!(state.available && !state.effective && !state.overridden);
        }
        let defaults = Switches::resolve(&cfg(WIRED), None, Mode::Hybrid);
        assert!(defaults.query_cache && defaults.off_topic_lexical_grounding);
    }

    #[test]
    fn full_blood_off_hands_control_back_to_the_sub_switches() {
        let c = cfg(&format!(
            "{WIRED}\n[search]\nfull_blood = false\nautocut_enabled = false\nmmr = 0\ndedup_adjacent = true\n"
        ));
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!sw.autocut, "an explicit sub-switch off must be honoured");
        assert!(!sw.mmr);
        assert!(sw.dedup_adjacent, "a sub-switch left on stays on");
        assert!(sw.rerank, "reranker.enabled = true is its own switch");
        assert!(sw.overridden_names().is_empty(), "nothing overridden in this mode");
    }

    #[test]
    fn full_blood_cannot_conjure_a_provider() {
        let c = cfg(OFFLINE);
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(sw.full_blood);
        assert!(!sw.vectors, "no provider, so no vector arm");
        assert!(!sw.rerank && !sw.margin_bypass);
        assert!(!sw.states.iter().any(|s| s.name == "vectors" && s.effective));
        let vectors = sw.states.iter().find(|s| s.name == "vectors").unwrap();
        assert!(!vectors.available, "unavailable is reported in SwitchState");
        // Offline mode is deliberate, not misconfigured: no noisy warning note.
        assert!(sw.unavailable_names().is_empty(), "{:?}", sw.unavailable_names());
    }

    #[test]
    fn wired_reranker_follows_full_blood_only_when_enabled_is_omitted() {
        for (setting, full, individual) in [
            ("enabled = true", true, true),
            ("enabled = 1", true, true),
            ("enabled = ' yes '", true, true),
            ("", true, false),
            ("enabled = false", false, false),
            ("enabled = 0", false, false),
            ("enabled = ' OFF '", false, false),
        ] {
            let c = cfg(&WIRED.replace("enabled = true", setting));
            for (master, expected) in [(None, full), (Some(true), full), (Some(false), individual)] {
                let sw = Switches::resolve(&c, master, Mode::Hybrid);
                assert_eq!((sw.rerank, sw.margin_bypass), (expected, expected), "{setting} {master:?}");
                let probe = Switches::resolve_for(&c, master, Mode::Hybrid, true);
                assert_eq!((probe.rerank, probe.margin_bypass), (expected, false), "{setting} {master:?}");
            }
        }
    }

    #[test]
    fn full_blood_overrides_disabled_synonyms_when_wired() {
        let c = cfg("[synonyms]\nenabled = false\ngroups = [['K8s', 'Kubernetes']]\n");
        assert!(Switches::resolve(&c, None, Mode::Hybrid).synonyms);
        assert!(!Switches::resolve(&c, Some(false), Mode::Hybrid).synonyms);
    }

    #[test]
    fn a_misconfigured_provider_is_reported_unavailable() {
        let c = cfg("[provider]\nkind = \"openai-compatible\"\nbase_url = \"https://example.invalid/v1\"\n");
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!sw.vectors);
        assert!(sw.unavailable_names().contains(&"vectors"));
    }

    #[test]
    fn per_call_mode_lexical_skips_the_vector_and_rerank_arms() {
        let c = cfg(WIRED);
        let sw = Switches::resolve(&c, None, Mode::Lexical);
        assert!(sw.full_blood);
        assert!(!sw.vectors, "lexical mode must not embed the query");
        assert!(!sw.rerank, "lexical mode must not call the reranker");
        assert!(!sw.margin_bypass);
        assert!(!sw.query_cache, "no query embedding means nothing to cache");
        assert!(sw.autocut, "lexical mode still cuts, prunes and dedups");
        assert!(sw.mmr && sw.proximity_boost && sw.backlink_boost);
    }

    #[test]
    fn a_per_call_full_blood_override_does_not_touch_the_config() {
        let c = cfg(&format!("{WIRED}\n[search]\nfull_blood = false\nautocut_enabled = false\n"));
        let off = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!off.autocut);
        let on = Switches::resolve(&c, Some(true), Mode::Hybrid);
        assert!(on.autocut, "--full-blood overrides for this call");
        // The config value is unchanged, so the next call is back to its own rules.
        let again = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!again.autocut);
        assert!(!c.search.full_blood);
    }

    #[test]
    fn a_switched_on_mechanism_with_no_endpoint_is_unavailable_not_silent() {
        let c = cfg("[provider]\nkind = \"openai-compatible\"\nmodel = \"m\"\n\n[reranker]\nenabled = true\n");
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!sw.rerank, "reranker.enabled with no base_url cannot run");
        let r = sw.states.iter().find(|s| s.name == "rerank").unwrap();
        assert!(r.configured && !r.available);
        assert!(sw.unavailable_names().contains(&"rerank"));
    }

    #[test]
    fn requested_rerank_without_an_endpoint_preserves_other_override_notes() {
        let c = cfg("[search]\nmmr = false");
        let mut sw = Switches::resolve(&c, None, Mode::Hybrid);
        let mut notes = Vec::new();
        sw.apply_request(Some(true), &mut notes);
        let r = sw.states.iter().find(|s| s.name == "rerank").unwrap();
        assert!(!r.available && !r.effective && !sw.rerank && !sw.margin_bypass);
        assert_eq!(notes, ["full_blood_override:mmr", "unavailable:rerank"]);
    }

    #[test]
    fn mode_parsing_rejects_nonsense() {
        assert_eq!(Mode::parse("hybrid").unwrap(), Mode::Hybrid);
        assert_eq!(Mode::parse(" LEXICAL ").unwrap(), Mode::Lexical);
        assert_eq!(Mode::parse("bm25").unwrap(), Mode::Lexical);
        let err = Mode::parse("semantic").unwrap_err().to_string();
        assert!(err.contains("semantic") && err.contains("hybrid"), "{err}");
    }

    #[test]
    fn lexical_grounding_follows_off_topic_signal_when_full_blood_is_off() {
        let c = cfg(&format!(
            "{WIRED}\n[search]\nfull_blood = false\noff_topic_signal = false\noff_topic_lexical_grounding = true\n"
        ));
        let sw = Switches::resolve(&c, None, Mode::Hybrid);
        assert!(!sw.off_topic_signal);
        assert!(
            !sw.off_topic_lexical_grounding,
            "lexical grounding cannot be effective when off_topic_signal is off"
        );
        assert!(!sw.unavailable_names().contains(&"off_topic_lexical_grounding"));
    }

    #[test]
    fn mode_lexical_does_not_mark_off_topic_lexical_grounding_unavailable() {
        let c = cfg(WIRED);
        let sw = Switches::resolve(&c, None, Mode::Lexical);
        assert!(!sw.off_topic_signal && !sw.off_topic_lexical_grounding);
        assert!(
            !sw.unavailable_names().contains(&"off_topic_lexical_grounding"),
            "mode=lexical mutes vector features cleanly without marking them unavailable: {:?}",
            sw.unavailable_names()
        );
    }

    #[test]
    fn auto_sync_is_not_overridden_by_full_blood() {
        // `full_blood` defaults to true and forces retrieval mechanisms on; the
        // background gate spawns processes, so an explicit `false` must survive
        // both the default and an explicit `--full-blood on`.
        let c = cfg("[provider]\nkind = \"none\"\n[search]\nauto_sync = 0\n");
        for full_blood in [None, Some(true)] {
            let sw = Switches::resolve(&c, full_blood, Mode::Hybrid);
            assert!(!sw.auto_sync, "full_blood={full_blood:?} must not re-enable auto_sync=0");
            let state = sw.states.iter().find(|s| s.name == "auto_sync").unwrap();
            assert!(!state.effective && !state.overridden, "{state:?}");
            assert!(!sw.overridden_names().contains(&"auto_sync"));
        }
    }
}
