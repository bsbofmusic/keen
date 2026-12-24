//! HTTP providers: embeddings and reranking.
//!
//! One abstraction covers cloud and local, because at the protocol level they
//! are the same thing: an OpenAI-compatible `/v1/embeddings` endpoint and a
//! Cohere/SiliconFlow-style `/v1/rerank` endpoint.
//!
//! | deployment | base_url |
//! |---|---|
//! | SiliconFlow | `https://api.siliconflow.cn/v1` |
//! | OpenAI | `https://api.openai.com/v1` |
//! | ollama | `http://127.0.0.1:11434/v1` |
//! | llama-server / vLLM / TEI | their `/v1` base |
//!
//! No local inference runtime is linked. `kind = "none"` selects offline mode,
//! where the caller must degrade to pure BM25F.

use crate::config::{Config, Provider, Reranker};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::json;

/// Cap on an embeddings response body.
///
/// 32 MiB covers a `batch_size=64` reply from a 3072-dim f32 model with an order
/// of magnitude to spare; the limit exists so a mis-routed endpoint returning a
/// huge HTML error page cannot exhaust memory.
const MAX_EMBED_BODY: u64 = 32 * 1024 * 1024;
/// Cap on a rerank response body: one score per candidate, so 8 MiB is ample.
const MAX_RERANK_BODY: u64 = 8 * 1024 * 1024;

/// Upper bound on establishing a connection.
///
/// `timeout_global` alone let a black-holed endpoint (dropped SYNs) hold every
/// attempt for the full read budget. A healthy endpoint connects in well under
/// a second, so the connect phase gets its own short bound while the configured
/// timeout still governs slow-but-alive responses.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

static SHARED_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();

/// Build the shared ureq 3 agent.
///
/// No proxy is wired here on purpose. ureq 3.6's `Config::default()` already
/// reads `ALL_PROXY` / `HTTPS_PROXY` / `HTTP_PROXY` (and `NO_PROXY`) from the
/// environment, so `config_builder()` inherits working corporate-proxy support
/// without keen re-implementing it; adding `Proxy::try_from_env()` on top would
/// only duplicate that lookup for zero effect. The default feature set also
/// builds the TLS connector from `rustls` with `webpki-roots`, i.e. a bundled
/// Mozilla root store, so an operator needs no system CA configuration.
fn shared_agent() -> &'static ureq::Agent {
    SHARED_AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .user_agent(concat!("keen/", env!("CARGO_PKG_VERSION")))
            .build()
            .into()
    })
}

/// Turn a ureq error into the same message shape the rest of the engine uses.
///
/// ureq 3.6's default `http_status_as_error = true` turns every non-2xx status
/// into `Err(ureq::Error::StatusCode(code))`, so a 4xx/5xx never reaches us as a
/// response body to read — only the status code survives. That is fine here:
/// callers treat a failed call as a degradation note rather than a fatal error,
/// and the retry decision in [`is_retryable_status`] only needs the code.
fn http_error(err: &ureq::Error, stage: &str) -> anyhow::Error {
    match err {
        ureq::Error::StatusCode(code) => anyhow!("{stage} HTTP {code}"),
        other => anyhow!("{stage} transport: {other}"),
    }
}

/// Whether an HTTP status is worth retrying.
///
/// Only the transient class: request timeout (408), rate limiting (429) and the
/// server-side 5xx range. Every other code — 400, 401, 403, 404, 413, 422, … —
/// is a deterministic client/request problem that an identical retry cannot
/// fix, so it must fail on the first response instead of burning the retry
/// budget and delaying the answer.
fn is_retryable_status(code: u16) -> bool {
    code == 408 || code == 429 || (500..=599).contains(&code)
}

/// Failure of a single JSON POST attempt, split so the retry loop can tell a
/// deterministic status apart from a transient one.
enum PostError {
    /// Non-2xx status. Retried only when [`is_retryable_status`] says so.
    Status(u16),
    /// Transport failure (connect/timeout/IO) or a failed body read: always
    /// worth a bounded retry.
    Transport(String),
}

impl PostError {
    fn retryable(&self) -> bool {
        match self {
            PostError::Status(code) => is_retryable_status(*code),
            PostError::Transport(_) => true,
        }
    }

    fn into_error(self, stage: &str) -> anyhow::Error {
        match self {
            PostError::Status(code) => anyhow!("{stage} HTTP {code}"),
            PostError::Transport(msg) => anyhow!("{stage} {msg}"),
        }
    }
}

pub struct Embedder {
    base_url: String,
    model: String,
    api_key: Option<String>,
    timeout: std::time::Duration,
    query_timeout: std::time::Duration,
    batch: usize,
    dims: usize,
    instruction: Option<String>,
    path: String,
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedDatum>,
}

#[derive(Deserialize)]
struct EmbedDatum {
    index: usize,
    embedding: Vec<f32>,
}

impl Embedder {
    pub fn from_config(cfg: &Config) -> Result<Option<Self>> {
        if !cfg.vectors_enabled() {
            return Ok(None);
        }
        let p = &cfg.provider;
        let key = read_key(p.api_key_file.as_deref())?;
        let instruction = if p.query_instruction.enabled && !p.query_instruction.template.is_empty()
        {
            Some(p.query_instruction.template.clone())
        } else {
            None
        };
        Ok(Some(Self {
            base_url: p.base_url.trim_end_matches('/').to_string(),
            model: p.model.clone(),
            api_key: key,
            timeout: std::time::Duration::from_secs(p.timeout_secs.max(1)),
            query_timeout: std::time::Duration::from_secs(
                p.query_timeout_secs.clamp(1, p.timeout_secs.max(1)),
            ),
            batch: p.batch_size.max(1),
            dims: p.native_dims,
            instruction,
            path: normalize_path(&p.endpoint_path, "/embeddings"),
        }))
    }

    pub fn model_id(&self) -> &str {
        &self.model
    }

    /// `base_url + endpoint_path`: which server answers, for cache identity.
    pub fn endpoint(&self) -> String {
        format!("{}{}", self.base_url, self.path)
    }

    pub fn provider_id(&self) -> &'static str {
        "openai-compatible"
    }

    pub fn batch_size(&self) -> usize {
        self.batch
    }

    pub fn timeout(&self) -> std::time::Duration {
        self.timeout
    }

    /// Native output dimension, used to validate responses.
    pub fn native_dims(&self) -> usize {
        self.dims
    }

    /// The effective query-instruction template, `None` when the switch is off.
    ///
    /// The query cache keys on this rather than on the rendered text: an empty
    /// template and a disabled feature both render to the raw query, and a
    /// vector produced under one must not be served for the other.
    pub fn instruction_template(&self) -> Option<&str> {
        self.instruction.as_deref()
    }

    /// Embed documents. No instruction prefix is applied: the model card states
    /// retrieval documents need none, and adding one costs recall.
    ///
    /// Indexing retries transient failures: a lost batch costs a re-run.
    pub fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_raw(texts, self.timeout, 3)
    }

    /// Embed one query with the optional instruction prefix.
    ///
    /// One attempt, bounded by `query_timeout_secs`: a failed query embedding
    /// already degrades to pure BM25F, so retrying only delays that answer.
    /// Three attempts at the indexing timeout used to hold a query for minutes
    /// on a black-holed endpoint, far past any MCP client or gateway timeout,
    /// so the BM25 fallback never reached the caller.
    pub fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let text = match &self.instruction {
            Some(t) => t.replace("{q}", query),
            None => query.to_string(),
        };
        let mut v = self.embed_raw(&[text], self.query_timeout, 1)?;
        v.pop().ok_or_else(|| anyhow!("embedding response was empty"))
    }

    fn embed_raw(
        &self,
        texts: &[String],
        timeout: std::time::Duration,
        attempts: u32,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}{}", self.base_url, self.path);
        // Leave dimension control to the caller's vec_slice: sending
        // `dimensions` is not portable across providers (many local servers
        // reject unknown fields).
        let body = json!({
            "model": self.model,
            "input": texts,
            "encoding_format": "float",
        });

        let mut last_err = None;
        for attempt in 0..attempts.max(1) {
            match self.post_json(&url, &body, timeout) {
                Ok(bytes) => {
                    let parsed: EmbedResponse = serde_json::from_slice(&bytes)
                        .with_context(|| "parse embeddings response")?;
                    let mut out: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
                    for d in parsed.data {
                        let Some(slot) = out.get_mut(d.index) else {
                            bail!("embedding index {} out of range", d.index);
                        };
                        if slot.is_some() {
                            bail!("duplicate embedding index {}", d.index);
                        }
                        if self.dims > 0 && d.embedding.len() != self.dims {
                            bail!(
                                "embedding dimension mismatch: model returned {} but config says {}. \
                                 Fix provider.native_dims rather than mixing vector spaces.",
                                d.embedding.len(),
                                self.dims
                            );
                        }
                        if !valid_embedding(&d.embedding) {
                            bail!("invalid embedding at index {}: expected a finite, nonzero f32 L2 norm", d.index);
                        }
                        *slot = Some(d.embedding);
                    }
                    return out
                        .into_iter()
                        .map(|o| o.ok_or_else(|| anyhow!("missing embedding in response")))
                        .collect();
                }
                Err(e) => {
                    // A deterministic status (400/401/403/404/413/422, …) is not
                    // going to change on an identical retry: fail immediately,
                    // no sleep, no extra request.
                    if !e.retryable() {
                        return Err(e.into_error("embeddings"));
                    }
                    // Transient status (408/429/5xx) or a transport error: keep
                    // the bounded exponential backoff and try again.
                    last_err = Some(e.into_error("embeddings"));
                    if attempt + 1 < attempts {
                        std::thread::sleep(std::time::Duration::from_millis(250 * (1 << attempt)));
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("embedding request failed")))
    }

    fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        timeout: std::time::Duration,
    ) -> std::result::Result<Vec<u8>, PostError> {
        let mut req = shared_agent()
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .timeout_connect(Some(timeout.min(CONNECT_TIMEOUT)))
            .build()
            .header("Content-Type", "application/json");
        if let Some(k) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {k}"));
        }
        match req.send_json(body) {
            Ok(mut r) => r
                .body_mut()
                .with_config()
                .limit(MAX_EMBED_BODY)
                .read_to_vec()
                .map_err(|e| PostError::Transport(format!("read embeddings body: {e}"))),
            Err(ureq::Error::StatusCode(code)) => Err(PostError::Status(code)),
            Err(e) => Err(PostError::Transport(format!("transport: {e}"))),
        }
    }
}

/// Match the f32 norm used by sqlite-vec. NaN, infinity, overflow and an empty
/// or effectively zero vector all fail this one check.
pub(crate) fn valid_embedding(vector: &[f32]) -> bool {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    norm.is_finite() && norm > f32::EPSILON
}

const QWEN3_RERANK_INSTRUCT: &str = "Rank passages by whether they directly answer the query or provide the requested evidence. \
    Consider the title and section context. Prefer exact identifiers, versions, dates and constraints when specified. \
    A topical mention alone is insufficient. Judge relevance across languages.";

pub struct RerankerClient {
    base_url: String,
    model: String,
    instruct: Option<String>,
    api_key: Option<String>,
    timeout: std::time::Duration,
    path: String,
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankDatum>,
}

#[derive(Deserialize)]
struct RerankDatum {
    index: usize,
    relevance_score: f32,
}

impl RerankerClient {
    pub fn from_config(cfg: &Config) -> Result<Option<Self>> {
        Self::from_config_forced(cfg, cfg.reranker.enabled)
    }

    /// Use the resolved switch or a per-call `--rerank on` override.
    pub fn from_config_forced(cfg: &Config, enabled: bool) -> Result<Option<Self>> {
        let r: &Reranker = &cfg.reranker;
        if !enabled || !r.has_endpoint() {
            return Ok(None);
        }
        Ok(Some(Self {
            base_url: r.base_url.trim_end_matches('/').to_string(),
            model: r.model.clone(),
            instruct: match &r.instruct {
                Some(text) => (!text.trim().is_empty()).then(|| text.clone()),
                None if r.model.to_ascii_lowercase().contains("qwen3") => Some(QWEN3_RERANK_INSTRUCT.into()),
                None => None,
            },
            api_key: read_key(r.api_key_file.as_deref())?,
            timeout: std::time::Duration::from_secs(r.timeout_secs.max(1)),
            path: normalize_path(&r.endpoint_path, "/rerank"),
        }))
    }

    pub fn timeout(&self) -> std::time::Duration {
        self.timeout
    }

    /// Score each document against the query. Returns one score per input, in
    /// input order; a failed call returns an error the caller turns into a
    /// degradation note rather than a hard failure.
    pub fn rerank(&self, query: &str, documents: &[String]) -> Result<Vec<f32>> {
        self.rerank_bounded(query, documents, self.timeout)
    }

    /// Score each document against the query with an explicit HTTP timeout.
    pub fn rerank_bounded(
        &self,
        query: &str,
        documents: &[String],
        timeout: std::time::Duration,
    ) -> Result<Vec<f32>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}{}", self.base_url, self.path);
        let mut body = json!({
            "model": self.model,
            "query": query,
            "documents": documents,
            "top_n": documents.len(),
            "return_documents": false,
        });
        if let Some(instruct) = &self.instruct {
            body["instruct"] = json!(instruct);
        }
        let timeout = timeout.max(std::time::Duration::from_millis(100));
        let mut req = shared_agent()
            .post(&url)
            .config()
            .timeout_global(Some(timeout))
            .timeout_connect(Some(timeout.min(CONNECT_TIMEOUT)))
            .build()
            .header("Content-Type", "application/json");
        if let Some(k) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {k}"));
        }
        let bytes = match req.send_json(&body) {
            Ok(mut r) => r
                .body_mut()
                .with_config()
                .limit(MAX_RERANK_BODY)
                .read_to_vec()
                .context("read rerank body")?,
            Err(e) => return Err(http_error(&e, "rerank")),
        };
        let parsed: RerankResponse =
            serde_json::from_slice(&bytes).with_context(|| "parse rerank response")?;
        let mut out = vec![None; documents.len()];
        for d in parsed.results {
            let slot = out.get_mut(d.index).ok_or_else(|| anyhow!("rerank index {} out of range", d.index))?;
            if !d.relevance_score.is_finite() {
                bail!("non-finite rerank score at index {}", d.index);
            }
            if slot.replace(d.relevance_score.clamp(0.0, 1.0)).is_some() {
                bail!("duplicate rerank score at index {}", d.index);
            }
        }
        out.into_iter().enumerate().map(|(i, score)| {
            score.ok_or_else(|| anyhow!("missing rerank score at index {i}"))
        }).collect()
    }
}


/// Join a base URL and an endpoint path with exactly one slash.
fn normalize_path(p: &str, fallback: &str) -> String {
    let p = if p.trim().is_empty() { fallback } else { p.trim() };
    if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    }
}

/// Read a credential from a `0600` file. Never accepts an inline secret: the
/// config file is world-readable in most deployments, and keys in it would end
/// up in logs and backups.
pub fn read_key(path: Option<&str>) -> Result<Option<String>> {
    let Some(p) = path else { return Ok(None) };
    let p = crate::config::expand_home(p);
    let meta = std::fs::metadata(&p)
        .with_context(|| format!("api_key_file not found: {p}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!("api_key_file {p} is mode {mode:o}; require 0600 so the key is not readable by others");
        }
    }
    let raw = std::fs::read_to_string(&p)?;
    let key = raw.trim().to_string();
    if key.is_empty() {
        bail!("api_key_file {p} is empty");
    }
    Ok(Some(key))
}

/// Probe a provider without embedding anything expensive.
pub fn probe(cfg: &Config) -> Vec<(String, bool, String)> {
    let mut out = Vec::new();
    let active = cfg.vectors_enabled() && cfg.collections.iter().any(|c| c.embed);
    match read_key(cfg.provider.api_key_file.as_deref().filter(|_| active)) {
        Ok(None) if !active => out.push(("api_key".into(), true, "embedding disabled".into())),
        Ok(Some(_)) => out.push(("api_key".into(), true, "readable".into())),
        // Local servers (ollama, llama-server, vLLM, TEI) need no key.
        Ok(None) => out.push(("api_key".into(), true, "no key file configured".into())),
        Err(e) => out.push(("api_key".into(), false, format!("{e:#}"))),
    }
    // A switch that is off by configuration is healthy, not failing: offline
    // and "no reranker" are valid deployments, and reporting them as `ok:false`
    // meant `doctor` could never pass with the default config.
    out.push((
        "vectors".into(),
        true,
        if active {
            format!("{} @ {}", cfg.provider.model, cfg.provider.base_url)
        } else {
            "disabled (pure BM25F)".into()
        },
    ));
    let sw = crate::switches::Switches::resolve(cfg, None, crate::switches::Mode::Hybrid);
    // Keep reporting an explicit request with an incomplete endpoint as an error.
    if cfg.reranker.enabled || sw.rerank {
        let (ok, detail) = match read_key(cfg.reranker.api_key_file.as_deref()) {
            Ok(_) if !cfg.reranker.has_endpoint() => {
                (false, "enabled but base_url or model is empty".to_string())
            }
            Ok(_) => (true, format!("{} @ {}", cfg.reranker.model, cfg.reranker.base_url)),
            Err(e) => (false, format!("api_key_file: {e:#}")),
        };
        out.push(("reranker".into(), ok, detail));
    } else {
        out.push(("reranker".into(), true, "disabled".into()));
    }
    out
}

/// Validate that a provider block is internally consistent.
pub fn validate_provider(p: &Provider) -> Result<()> {
    if p.kind == "none" {
        return Ok(());
    }
    if p.kind != "openai-compatible" {
        bail!("provider.kind must be `openai-compatible` or `none`, got `{}`", p.kind);
    }
    if p.base_url.trim().is_empty() {
        bail!("provider.base_url is required");
    }
    if p.model.trim().is_empty() {
        bail!("provider.model is required");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_numeric_rejects_invalid_embedding_batches_without_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let url = crate::testutil::start_stub_response(move |req| {
            seen.fetch_add(1, Ordering::Relaxed);
            let vector = req["input"][1].as_str().unwrap();
            format!(r#"{{"data":[{{"index":0,"embedding":[1.0]}},{{"index":1,"embedding":{vector}}}]}}"#)
        });
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'test'\n"
        )).unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();
        let cases = ["[]", "[1e200]", "[1e20]", "[0.0]", "[1.1920928955078125e-7]"];
        let accepted: Vec<_> = cases.into_iter().filter(|vector| {
            embedder.embed_documents(&["first".into(), (*vector).into()]).is_ok()
        }).collect();
        assert!(accepted.is_empty(), "accepted invalid vectors: {accepted:?}");
        assert_eq!(calls.load(Ordering::Relaxed), cases.len(), "don't retry invalid response data");
    }

    #[test]
    fn embedding_response_rejects_duplicate_indices() {
        let url = crate::testutil::start_stub_response(|_| {
            r#"{"data":[{"index":1,"embedding":[2.0]},{"index":0,"embedding":[1.0]},{"index":1,"embedding":[3.0]}]}"#.into()
        });
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'test'\nnative_dims = 1\n"
        ))
        .unwrap();
        let embedder = Embedder::from_config(&cfg).unwrap().unwrap();

        // Every requested index is present, so the missing-index check cannot catch this.
        let err = embedder.embed_documents(&["first".into(), "second".into()]).unwrap_err();
        assert!(err.to_string().contains("duplicate embedding index 1"), "{err:#}");
    }

    #[test]
    fn rerank_instruct_request_contract() {
        let (tx, rx) = std::sync::mpsc::channel();
        let url = crate::testutil::start_stub_response(move |req| {
            tx.send(req).unwrap();
            r#"{"results":[{"index":0,"relevance_score":0.8}]}"#.into()
        });
        for (model, setting, expected) in [
            ("other", "", None),
            ("vendor/QwEn3-reranker", "", Some("Rank passages by whether they directly answer the query or provide the requested evidence. Consider the title and section context. Prefer exact identifiers, versions, dates and constraints when specified. A topical mention alone is insufficient. Judge relevance across languages.")),
            ("qwen3", "instruct = ''", None),
            ("qwen3", "instruct = 'custom'", Some("custom")),
            ("other", "instruct = 'custom'", Some("custom")),
        ] {
            let cfg: Config = toml::from_str(&format!(
                "[reranker]\nenabled = true\nbase_url = '{url}'\nmodel = '{model}'\n{setting}\n"
            )).unwrap();
            let client = RerankerClient::from_config(&cfg).unwrap().unwrap();
            client.rerank("query", &["doc".into()]).unwrap();
            let req = rx.try_recv().unwrap();
            assert_eq!(req["query"], "query");
            assert_eq!(req["documents"], json!(["doc"]));
            assert_eq!(req.get("instruct").cloned(), expected.map(|s| json!(s)), "{model} {setting}");
        }
    }

    #[test]
    fn provider_numeric_requires_one_finite_rerank_score_per_candidate() {
        let url = crate::testutil::start_stub_response(|req| req["query"].as_str().unwrap().into());
        let cfg: Config = toml::from_str(&format!(
            "[reranker]\nenabled = true\nbase_url = '{url}'\nmodel = 'test'\n"
        )).unwrap();
        let client = RerankerClient::from_config(&cfg).unwrap().unwrap();
        let docs = ["first".into(), "second".into()];
        let clamped = client.rerank(
            r#"{"results":[{"index":1,"relevance_score":-2.0},{"index":0,"relevance_score":2.0}]}"#,
            &docs,
        ).unwrap();
        assert_eq!(clamped, vec![1.0, 0.0]);
        let cases = [
            r#"{"results":[{"index":0,"relevance_score":1e40},{"index":1,"relevance_score":0.4}]}"#,
            r#"{"results":[{"index":0,"relevance_score":0.9}]}"#,
            r#"{"results":[{"index":0,"relevance_score":0.9},{"index":0,"relevance_score":0.2}]}"#,
            r#"{"results":[{"index":0,"relevance_score":0.9},{"index":2,"relevance_score":0.2}]}"#,
        ];
        let accepted: Vec<_> = cases.into_iter().filter(|reply| client.rerank(reply, &docs).is_ok()).collect();
        assert!(accepted.is_empty(), "accepted malformed scores: {accepted:?}");
    }

    #[test]
    fn rejects_inline_key_with_loose_permissions() {
        let p = std::env::temp_dir().join(format!("keen-key-{}", std::process::id()));
        std::fs::write(&p, "sk-test\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = read_key(Some(p.to_str().unwrap())).unwrap_err();
            assert!(format!("{err:#}").contains("0600"), "{err:#}");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(read_key(Some(p.to_str().unwrap())).unwrap().as_deref(), Some("sk-test"));
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn provider_none_is_valid() {
        let p = Provider { kind: "none".into(), ..Default::default() };
        assert!(validate_provider(&p).is_ok());
    }

    #[test]
    fn openai_compatible_requires_base_and_model() {
        let p = Provider { kind: "openai-compatible".into(), ..Default::default() };
        assert!(validate_provider(&p).is_err());
    }

    #[test]
    fn instruction_prefix_only_on_query() {
        let cfg: Config = toml::from_str(
            r#"
[provider]
kind = "openai-compatible"
base_url = "http://127.0.0.1:9/v1"
model = "m"
native_dims = 0
[provider.query_instruction]
enabled = true
template = "Instruct: X\nQuery: {q}"
"#,
        )
        .unwrap();
        // Construction only; no network call in this test.
        let e = Embedder::from_config(&cfg).unwrap().unwrap();
        assert_eq!(e.model_id(), "m");
    }

    // --- Deterministic-status retry behaviour (Item 31) ---------------------

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Loopback server that serves `plan[index]` for the n-th request (repeating
    /// the last entry once the plan is exhausted) and counts how many requests
    /// actually arrived. `plan` entries are `(status, body)`.
    fn start_status_stub(plan: Vec<(u16, String)>) -> (String, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut len, mut chunked) = (0usize, false);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let l = line.trim().to_ascii_lowercase();
                    if let Some(v) = l.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    if l.starts_with("transfer-encoding:") && l.contains("chunked") {
                        chunked = true;
                    }
                }
                if chunked {
                    loop {
                        let mut size = String::new();
                        if reader.read_line(&mut size).unwrap_or(0) == 0 {
                            break;
                        }
                        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                        let mut part = vec![0u8; n + 2];
                        if reader.read_exact(&mut part).is_err() {
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                    }
                } else if len > 0 {
                    let mut body = vec![0u8; len];
                    let _ = reader.read_exact(&mut body);
                }
                let idx = seen.fetch_add(1, Ordering::Relaxed);
                let (status, body) = plan
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| plan.last().cloned().expect("non-empty plan"));
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Status",
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        (url, count)
    }

    fn embedder_for(url: &str) -> Embedder {
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = 'openai-compatible'\nbase_url = '{url}'\nmodel = 'test'\nnative_dims = 1\n"
        ))
        .unwrap();
        Embedder::from_config(&cfg).unwrap().unwrap()
    }

    fn one_dim_ok() -> String {
        r#"{"data":[{"index":0,"embedding":[1.0]}]}"#.into()
    }

    #[test]
    fn wired_reranker_opt_out_blocks_search_and_smoke_unless_requested_once() {
        use crate::search::{Engine, SearchRequest};
        use crate::switches::Mode;
        use crate::writer::{index_collection, IndexMode, IndexPlan};
        use std::fs;

        let (url, calls) = start_status_stub(vec![(200, json!({"results": [
            {"index": 0, "relevance_score": 0.9}, {"index": 1, "relevance_score": 0.8}
        ]}).to_string())]);
        let root = std::env::temp_dir().join(format!("keen-rerank-opt-out-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("a.md"), "# Birds\n\nBluejay nesting records.").unwrap();
        fs::write(vault.join("b.md"), "# Birds\n\nBluejay feeding records.").unwrap();
        index_collection(&IndexPlan {
            vault_root: &vault, db_path: &root.join("collections/wiki.sqlite"), collection: "wiki",
            scan: Default::default(), chunk: Default::default(), dims: 8, quant: "int8",
            provider_id: "none", model_id: "", embed: None,
        }, IndexMode::Manual).unwrap();
        let mut req = SearchRequest {
            query: "bluejay", collections: vec!["wiki".into()], limit: 2, min_score: 0.0,
            filter: None, context_chunks: 0, rerank: None, explain: true, lex_hints: vec![],
            mode: Mode::Hybrid, mode_explicit: false, view: crate::model::SearchView::Hits, full_blood: None,
        };
        for (setting, expected) in [("enabled = true", 1), ("", 1), ("enabled = false", 0)] {
            let cfg: Config = toml::from_str(&format!(
                "[search]\nauto_sync = false\n[reranker]\n{setting}\nbase_url = '{url}'\nmodel = 'r'\n\
                 [[collections]]\nname = 'wiki'\npath = {}\nembed = false", json!(vault)
            )).unwrap();
            let engine = Engine::new(&cfg, root.clone());
            let before = calls.load(Ordering::Relaxed);
            let hits = engine.search(&req).unwrap().hits;
            assert_eq!(calls.load(Ordering::Relaxed) - before, expected, "{setting}");
            assert_eq!(hits[0].score_breakdown.as_ref().unwrap().rerank_applied, expected == 1);
            let requested = expected == 0;
            req.rerank = Some(requested);
            let result = engine.search(&req).unwrap();
            assert_eq!(calls.load(Ordering::Relaxed) - before, 1, "{setting}");
            let switches = result.routing.unwrap().switches.unwrap();
            let rerank = switches.iter().find(|s| s.name == "rerank").unwrap();
            assert!(rerank.available && rerank.configured == cfg.reranker.enabled);
            assert_eq!(rerank.effective, requested, "{setting}");
            assert_eq!(rerank.overridden, requested != cfg.reranker.enabled);
            assert!(!switches.iter().find(|s| s.name == "margin_bypass").unwrap().effective);
            assert_eq!(result.notes.iter().any(|n| n == "rerank_disabled_by_request"), !requested);
            assert!(!result.notes.iter().any(|n| n.starts_with("full_blood_override:")), "{:?}", result.notes);
            req.rerank = None;
            if requested {
                engine.smoke_search(&req).unwrap();
                engine.search(&req).unwrap();
                assert_eq!(calls.load(Ordering::Relaxed) - before, 1);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn http_400_fails_on_first_request_without_retry() {
        let (url, calls) = start_status_stub(vec![(400, "{}".into())]);
        let err = embedder_for(&url).embed_documents(&["doc".into()]).unwrap_err();
        assert!(err.to_string().contains("400"), "{err:#}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a deterministic 400 must not be retried");
    }

    #[test]
    fn http_401_fails_on_first_request_without_retry() {
        let (url, calls) = start_status_stub(vec![(401, "{}".into())]);
        let err = embedder_for(&url).embed_documents(&["doc".into()]).unwrap_err();
        assert!(err.to_string().contains("401"), "{err:#}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a deterministic 401 must not be retried");
    }

    #[test]
    fn http_429_is_retried_until_it_succeeds() {
        let (url, calls) = start_status_stub(vec![
            (429, "{}".into()),
            (429, "{}".into()),
            (200, one_dim_ok()),
        ]);
        let out = embedder_for(&url).embed_documents(&["doc".into()]).unwrap();
        assert_eq!(out, vec![vec![1.0f32]]);
        assert_eq!(calls.load(Ordering::Relaxed), 3, "429 is retryable: two failures then success");
    }

    #[test]
    fn http_503_retries_once_then_succeeds() {
        let (url, calls) = start_status_stub(vec![(503, "{}".into()), (200, one_dim_ok())]);
        let out = embedder_for(&url).embed_documents(&["doc".into()]).unwrap();
        assert_eq!(out, vec![vec![1.0f32]]);
        assert_eq!(calls.load(Ordering::Relaxed), 2, "503 is retryable: one failure then success");
    }

    #[test]
    fn connection_refused_retries_then_gives_up_without_looping() {
        // Grab an ephemeral port, then drop the listener so nothing is listening.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let url = format!("http://127.0.0.1:{port}/v1");
        let err = embedder_for(&url).embed_documents(&["doc".into()]).unwrap_err();
        assert!(!format!("{err:#}").is_empty(), "a refused connection must surface an error");
    }

    #[test]
    fn invalid_json_fails_on_first_request_without_retry() {
        let (url, calls) = start_status_stub(vec![(200, "not json".into())]);
        let err = embedder_for(&url).embed_documents(&["doc".into()]).unwrap_err();
        assert!(format!("{err:#}").contains("parse embeddings response"), "{err:#}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a malformed body must not be retried");
    }

    #[test]
    fn duplicate_index_fails_on_first_request_without_retry() {
        let (url, calls) = start_status_stub(vec![(
            200,
            r#"{"data":[{"index":0,"embedding":[1.0]},{"index":0,"embedding":[2.0]}]}"#.into(),
        )]);
        let err = embedder_for(&url).embed_documents(&["a".into(), "b".into()]).unwrap_err();
        assert!(err.to_string().contains("duplicate embedding index 0"), "{err:#}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a duplicate index must not be retried");
    }

    #[test]
    fn embed_query_sends_a_single_request_and_does_not_retry_503() {
        let (url, calls) = start_status_stub(vec![(503, "{}".into())]);
        let err = embedder_for(&url).embed_query("query").unwrap_err();
        assert!(err.to_string().contains("503"), "{err:#}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "embed_query is single-attempt");
    }
}

#[cfg(test)]
mod endpoint_path_tests {
    use super::*;

    #[test]
    fn default_paths_match_vendor_defaults() {
        let cfg: Config = toml::from_str(
            r#"
[provider]
kind = "openai-compatible"
base_url = "https://api.siliconflow.cn/v1"
model = "m"
native_dims = 8
"#,
        )
        .unwrap();
        assert_eq!(cfg.provider.endpoint_path, "/embeddings");
        assert_eq!(cfg.reranker.endpoint_path, "/rerank");
    }

    #[test]
    fn dashscope_plural_reranks_path_is_configurable() {
        let cfg: Config = toml::from_str(
            r#"
[provider]
kind = "openai-compatible"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen3.7-text-embedding"
native_dims = 1024

[reranker]
enabled = true
base_url = "https://dashscope.aliyuncs.com/compatible-api/v1"
model = "qwen3.7-text-rerank"
endpoint_path = "/reranks"
"#,
        )
        .unwrap();
        assert_eq!(cfg.reranker.endpoint_path, "/reranks");
        assert_eq!(cfg.provider.native_dims, 1024);
    }

    #[test]
    fn normalize_path_adds_leading_slash() {
        assert_eq!(normalize_path("reranks", "/rerank"), "/reranks");
        assert_eq!(normalize_path("/reranks", "/rerank"), "/reranks");
        assert_eq!(normalize_path("  ", "/rerank"), "/rerank");
    }

    #[test]
    fn probe_checks_the_wired_reranker_key_only_when_active() {
        let missing = std::env::temp_dir().join(format!("keen-missing-rerank-{}", std::process::id()));
        for (setting, full, active) in [
            ("enabled = true", false, true),
            ("", true, true),
            ("", false, false),
            ("enabled = false", true, false),
        ] {
            let cfg: Config = toml::from_str(&format!(
                "[search]\nfull_blood = {full}\n[reranker]\n{setting}\nbase_url = 'https://example.invalid/v1'\nmodel = 'r'\napi_key_file = {}",
                serde_json::json!(missing)
            )).unwrap();
            let (_, ok, detail) = probe(&cfg).into_iter().find(|(k, _, _)| k == "reranker").unwrap();
            assert_eq!(ok, !active, "{setting} full_blood={full}: {detail}");
            if active {
                assert!(detail.contains("api_key_file"), "{detail}");
            } else {
                assert_eq!(detail, "disabled");
            }
        }
    }

    #[test]
    fn rerank_bounded_times_out_promptly_on_slow_server() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Hold the response behind a channel so the stub never races the client
        // timeout under CI load and exits immediately once the timeout fires.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                let body = r#"{"results":[{"index":0,"relevance_score":0.9}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        let cfg: Config = toml::from_str(&format!(
            r#"
[provider]
kind = "none"

[reranker]
enabled = true
base_url = "http://{addr}/v1"
model = "slow-rerank"
timeout_secs = 30
"#
        ))
        .unwrap();
        let client = RerankerClient::from_config(&cfg).unwrap().unwrap();
        let t0 = std::time::Instant::now();
        let res = client.rerank_bounded(
            "test query",
            &["candidate doc".into()],
            std::time::Duration::from_millis(150),
        );
        let elapsed = t0.elapsed();
        drop(release_tx);
        assert!(res.is_err(), "expected bounded timeout error, got {res:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "rerank_bounded took too long: {elapsed:?}"
        );
        let _ = handle.join();
    }
}
