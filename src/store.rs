//! S3 access via `object_store`. All keys are relative to the configured prefix.
//! See openspec/changes/carry-v0-1/design.md for this module's surface.
#![allow(dead_code)]

use crate::error::{CarryError, Result};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder, S3ConditionalPut};
use object_store::path::Path;
use object_store::{ObjectStore, PutMode, PutOptions, PutPayload, RetryConfig, UpdateVersion};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// Connection settings for one repository location.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreConfig {
    pub bucket: String,
    /// Key prefix without leading/trailing '/'. May be empty.
    pub prefix: String,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub allow_http: bool,
}

impl StoreConfig {
    /// Parse `s3://bucket/some/prefix`. Other fields are left default.
    pub fn from_repo_url(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("s3://")
            .ok_or_else(|| CarryError::Usage(format!("repo url must start with s3://: {url}")))?;
        let (bucket, prefix) = match rest.split_once('/') {
            Some((b, p)) => (b, p.trim_matches('/')),
            None => (rest, ""),
        };
        if bucket.is_empty() {
            return Err(CarryError::Usage(format!("repo url has no bucket: {url}")));
        }
        let allow_http = false;
        Ok(StoreConfig {
            bucket: bucket.to_string(),
            prefix: prefix.to_string(),
            allow_http,
            ..Default::default()
        })
    }
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<dyn ObjectStore>,
    prefix: String,
    bucket: String,
    /// Raw S3 access for what object_store cannot do (object versions). None for
    /// non-S3 stores (tests with InMemory).
    raw: Option<Arc<RawS3>>,
}

/// Signs plain S3 requests with the same credentials object_store uses.
struct RawS3 {
    base: String, // path-style: <endpoint>/<bucket>
    region: String,
    creds: object_store::aws::AwsCredentialProvider,
    http: reqwest::Client,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store(s3://{}/{})", self.bucket, self.prefix)
    }
}

/// Map an object_store error into the CLI error taxonomy.
pub(crate) fn map_err(e: object_store::Error) -> CarryError {
    use object_store::Error as E;
    match e {
        E::NotFound { path, .. } => CarryError::NotFound(path),
        E::AlreadyExists { path, .. } => CarryError::Conflict(format!("{path} already exists")),
        E::Precondition { path, .. } => {
            CarryError::Conflict(format!("{path} changed concurrently"))
        }
        E::NotSupported { source } => CarryError::Refused(format!("not supported: {source}")),
        other => classify(other.to_string()),
    }
}

/// `"abc"` -> `abc`; None when there are no quotes to drop (weak etags stay as they are).
fn unquoted(etag: &str) -> Option<&str> {
    let bare = etag.strip_prefix('"')?.strip_suffix('"')?;
    (!bare.is_empty()).then_some(bare)
}

fn classify(msg: String) -> CarryError {
    let m = msg.to_ascii_lowercase();
    let refused = [
        "403",
        "forbidden",
        "accessdenied",
        "access denied",
        "invalidaccesskeyid",
        "signaturedoesnotmatch",
        "401",
        "unauthorized",
        "nosuchbucket",
        "allaccessdisabled",
    ];
    let unreachable = [
        "error sending request",
        "connect",
        "dns",
        "timed out",
        "timeout",
        "connection",
        "broken pipe",
        "reset by peer",
        "unreachable",
    ];
    if refused.iter().any(|s| m.contains(s)) {
        CarryError::Refused(msg)
    } else if unreachable.iter().any(|s| m.contains(s)) {
        CarryError::Unreachable(msg)
    } else {
        CarryError::Internal(anyhow::anyhow!(msg))
    }
}

impl Store {
    pub fn new(cfg: &StoreConfig) -> Result<Self> {
        let mut b = AmazonS3Builder::from_env()
            .with_bucket_name(&cfg.bucket)
            .with_conditional_put(S3ConditionalPut::ETagMatch)
            .with_allow_http(cfg.allow_http)
            .with_retry(RetryConfig {
                max_retries: 3,
                retry_timeout: Duration::from_secs(20),
                ..Default::default()
            });
        if let Some(e) = &cfg.endpoint {
            b = b.with_endpoint(e);
            if e.starts_with("http://") {
                b = b.with_allow_http(true);
            }
        }
        b = b.with_region(cfg.region.clone().unwrap_or_else(|| {
            std::env::var("AWS_REGION")
                .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|_| "us-east-1".into())
        }));
        if let Some(k) = &cfg.access_key {
            b = b.with_access_key_id(k);
        }
        if let Some(s) = &cfg.secret_key {
            b = b.with_secret_access_key(s);
        }
        use object_store::aws::AmazonS3ConfigKey as K;
        let region = b
            .get_config_value(&K::Region)
            .unwrap_or_else(|| "us-east-1".into());
        let endpoint = b
            .get_config_value(&K::Endpoint)
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let s3: AmazonS3 = b
            .build()
            .map_err(|e| CarryError::Usage(format!("bad store settings: {e}")))?;
        let raw = RawS3 {
            base: format!("{}/{}", endpoint.trim_end_matches('/'), cfg.bucket),
            region,
            creds: s3.credentials().clone(),
            http: reqwest::Client::new(),
        };
        Ok(Store {
            inner: Arc::new(s3),
            prefix: cfg.prefix.trim_matches('/').to_string(),
            bucket: cfg.bucket.clone(),
            raw: Some(Arc::new(raw)),
        })
    }

    /// Alias kept for the design doc surface.
    pub fn from_settings(cfg: &StoreConfig) -> Result<Self> {
        Self::new(cfg)
    }

    /// Wrap any ObjectStore (used in tests with InMemory).
    pub fn from_object_store(inner: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Store {
            inner,
            prefix: prefix.trim_matches('/').to_string(),
            bucket: "custom".into(),
            raw: None,
        }
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The same bucket and credentials, rooted at `<prefix>/<sub>`. Used for per-user
    /// namespaces, so a user's objects can be listed and purged as one prefix.
    pub fn scoped(&self, sub: &str) -> Store {
        let sub = sub.trim_matches('/');
        let prefix = match (self.prefix.is_empty(), sub.is_empty()) {
            (_, true) => self.prefix.clone(),
            (true, false) => sub.to_string(),
            (false, false) => format!("{}/{}", self.prefix, sub),
        };
        Store {
            inner: self.inner.clone(),
            prefix,
            bucket: self.bucket.clone(),
            raw: self.raw.clone(),
        }
    }

    /// Delete every object version and delete marker under this store's prefix
    /// (ListObjectVersions + DeleteObject?versionId). This removes current objects too, so
    /// call it only on a prefix nobody may write meanwhile. Returns None for non-S3 stores
    /// and for stores without the versions API.
    pub async fn purge_versions(&self) -> Result<Option<usize>> {
        self.purge_versions_in("", &[], false).await
    }

    /// Version purge under `<prefix>/<sub>` (`sub` may name a single key). Every version of
    /// a key in `exclude` is kept. With `keep_live`, a key's live version (latest and not a
    /// delete marker) is kept: used for a lease key that another writer may have just taken.
    pub async fn purge_versions_in(
        &self,
        sub: &str,
        exclude: &[String],
        keep_live: bool,
    ) -> Result<Option<usize>> {
        let Some(raw) = &self.raw else {
            return Ok(None);
        };
        if self.prefix.trim_matches('/').is_empty() {
            return Err(CarryError::Internal(anyhow::anyhow!(
                "refusing to purge object versions of a whole bucket"
            )));
        }
        let root = format!("{}/", self.prefix);
        let list_prefix = format!("{root}{sub}");
        let mut n = 0;
        // Passes until one deletes nothing; within a pass, follow the listing's markers.
        for _ in 0..50 {
            let mut deleted = 0;
            let mut marker = String::new();
            loop {
                let url = format!(
                    "{}?prefix={}&versions={marker}",
                    raw.base,
                    enc(&list_prefix)
                );
                let body = match raw.send(reqwest::Method::GET, &url).await {
                    Ok(b) => b,
                    // a store without the versions API keeps no old versions to delete
                    Err(e) if e.to_string().contains("NotImplemented") => return Ok(None),
                    Err(CarryError::Refused(m)) => {
                        // no s3:ListBucketVersions: fine if the bucket was never versioned
                        let st = raw
                            .send(reqwest::Method::GET, &format!("{}?versioning=", raw.base))
                            .await
                            .ok()
                            .map(|b| xml_tag(&b, "Status").unwrap_or_default());
                        if st.as_deref() == Some("") {
                            return Ok(None);
                        }
                        return Err(CarryError::Refused(format!(
                            "cannot list object versions ({m}); current objects are deleted, \
                             older versions may remain on a versioned bucket"
                        )));
                    }
                    Err(e) => return Err(e),
                };
                for v in parse_versions(&body) {
                    let Some(rel) = v.key.strip_prefix(&root) else {
                        continue; // never outside our prefix
                    };
                    if exclude.iter().any(|x| x == rel) || (keep_live && v.latest && !v.marker) {
                        continue;
                    }
                    raw.send(
                        reqwest::Method::DELETE,
                        &format!("{}/{}?versionId={}", raw.base, enc_path(&v.key), enc(&v.id)),
                    )
                    .await?;
                    deleted += 1;
                }
                if xml_tag(&body, "IsTruncated").as_deref() != Some("true") {
                    break;
                }
                marker = format!(
                    "&key-marker={}&version-id-marker={}",
                    enc(&xml_tag(&body, "NextKeyMarker").unwrap_or_default()),
                    enc(&xml_tag(&body, "NextVersionIdMarker").unwrap_or_default())
                );
            }
            if deleted == 0 {
                return Ok(Some(n));
            }
            n += deleted;
        }
        Err(CarryError::Conflict(
            "object versions keep appearing (a concurrent writer?)".into(),
        ))
    }

    fn path(&self, key: &str) -> Path {
        let key = key.trim_start_matches('/');
        if self.prefix.is_empty() {
            Path::from(key)
        } else {
            Path::from(format!("{}/{}", self.prefix, key))
        }
    }

    pub async fn get(&self, key: &str) -> Result<Bytes> {
        let r = self.inner.get(&self.path(key)).await.map_err(map_err)?;
        r.bytes().await.map_err(map_err)
    }

    pub async fn get_opt(&self, key: &str) -> Result<Option<Bytes>> {
        match self.get(key).await {
            Ok(b) => Ok(Some(b)),
            Err(CarryError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn get_with_etag(&self, key: &str) -> Result<Option<(Bytes, String)>> {
        let r = match self.inner.get(&self.path(key)).await {
            Ok(r) => r,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(map_err(e)),
        };
        let etag = r.meta.e_tag.clone().unwrap_or_default();
        let b = r.bytes().await.map_err(map_err)?;
        Ok(Some((b, etag)))
    }

    /// Stream an object into `w` with bounded memory. Returns bytes written.
    pub async fn get_to<W: AsyncWrite + Unpin>(&self, key: &str, w: &mut W) -> Result<u64> {
        let r = self.inner.get(&self.path(key)).await.map_err(map_err)?;
        let mut s = r.into_stream();
        let mut n = 0u64;
        while let Some(chunk) = s.next().await {
            let chunk = chunk.map_err(map_err)?;
            n += chunk.len() as u64;
            w.write_all(&chunk)
                .await
                .map_err(|e| CarryError::Internal(anyhow::anyhow!("write: {e}")))?;
        }
        w.flush()
            .await
            .map_err(|e| CarryError::Internal(anyhow::anyhow!("flush: {e}")))?;
        Ok(n)
    }

    /// Object body as a stream of byte chunks (nothing buffered beyond one chunk).
    pub async fn get_stream(
        &self,
        key: &str,
    ) -> Result<futures::stream::BoxStream<'static, Result<Bytes>>> {
        let r = self.inner.get(&self.path(key)).await.map_err(map_err)?;
        Ok(r.into_stream().map(|c| c.map_err(map_err)).boxed())
    }

    /// Start a multipart upload (parts must be >= 5 MiB except the last on S3).
    pub async fn put_multipart(&self, key: &str) -> Result<Box<dyn object_store::MultipartUpload>> {
        self.inner
            .put_multipart(&self.path(key))
            .await
            .map_err(map_err)
    }

    pub async fn put(&self, key: &str, bytes: Bytes) -> Result<String> {
        let r = self
            .inner
            .put(&self.path(key), PutPayload::from_bytes(bytes))
            .await
            .map_err(map_err)?;
        Ok(r.e_tag.unwrap_or_default())
    }

    /// `If-None-Match: *`. Ok(false) if the key already exists.
    pub async fn put_if_absent(&self, key: &str, bytes: Bytes) -> Result<bool> {
        let opts = PutOptions {
            mode: PutMode::Create,
            ..Default::default()
        };
        match self
            .inner
            .put_opts(&self.path(key), PutPayload::from_bytes(bytes), opts)
            .await
        {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => Ok(false),
            Err(e) => Err(map_err(e)),
        }
    }

    /// `If-Match: etag`. Returns the new etag; precondition failure -> Conflict.
    ///
    /// Hetzner Object Storage hands out quoted etags but refuses a matching quoted
    /// `If-Match`, and honours the same etag without quotes. So a refused quoted etag is
    /// tried once more unquoted. Both forms name the same version, so a store that reads
    /// the bare form refuses it too when the object changed. A store that ignored a bare
    /// etag would accept a stale write here: `doctor` probes for exactly that (a stale
    /// etag must be refused) and reports conditional_writes false.
    pub async fn put_if_match(&self, key: &str, bytes: Bytes, etag: &str) -> Result<String> {
        match self.put_matching(key, bytes.clone(), etag).await {
            Err(CarryError::Conflict(m)) => match unquoted(etag) {
                Some(bare) => self.put_matching(key, bytes, bare).await,
                None => Err(CarryError::Conflict(m)),
            },
            r => r,
        }
    }

    async fn put_matching(&self, key: &str, bytes: Bytes, etag: &str) -> Result<String> {
        let opts = PutOptions {
            mode: PutMode::Update(UpdateVersion {
                e_tag: Some(etag.to_string()),
                version: None,
            }),
            ..Default::default()
        };
        match self
            .inner
            .put_opts(&self.path(key), PutPayload::from_bytes(bytes), opts)
            .await
        {
            Ok(r) => Ok(r.e_tag.unwrap_or_default()),
            Err(object_store::Error::Precondition { path, .. })
            | Err(object_store::Error::NotFound { path, .. }) => {
                Err(CarryError::Conflict(format!("{path} changed concurrently")))
            }
            Err(e) => Err(map_err(e)),
        }
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        match self.inner.delete(&self.path(key)).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(map_err(e)),
        }
    }

    pub async fn exists(&self, key: &str) -> Result<bool> {
        match self.inner.head(&self.path(key)).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(map_err(e)),
        }
    }

    /// Size and etag of an object, if present.
    pub async fn head(&self, key: &str) -> Result<Option<(u64, String)>> {
        match self.inner.head(&self.path(key)).await {
            Ok(m) => Ok(Some((m.size as u64, m.e_tag.unwrap_or_default()))),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(map_err(e)),
        }
    }

    /// Recursive listing; returned keys are relative to the store prefix.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let p = self.path(prefix.trim_end_matches('/'));
        let p = if prefix.trim_matches('/').is_empty() && self.prefix.is_empty() {
            None
        } else {
            Some(p)
        };
        let metas: Vec<_> = self
            .inner
            .list(p.as_ref())
            .try_collect()
            .await
            .map_err(map_err)?;
        let strip = if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        };
        let mut out: Vec<String> = metas
            .into_iter()
            .map(|m| m.location.to_string())
            .map(|s| s.strip_prefix(&strip).map(str::to_string).unwrap_or(s))
            .collect();
        out.sort();
        Ok(out)
    }

    /// Immediate "subdirectories" under `prefix` (relative names, no trailing '/').
    pub async fn list_dirs(&self, prefix: &str) -> Result<Vec<String>> {
        let p = self.path(prefix.trim_end_matches('/'));
        let r = self
            .inner
            .list_with_delimiter(Some(&p))
            .await
            .map_err(map_err)?;
        let mut out: Vec<String> = r
            .common_prefixes
            .into_iter()
            .filter_map(|c| c.filename().map(str::to_string))
            .collect();
        out.sort();
        Ok(out)
    }
}

impl RawS3 {
    async fn send(&self, method: reqwest::Method, url: &str) -> Result<String> {
        let cred = self.creds.get_credential().await.map_err(map_err)?;
        let mut req = self
            .http
            .request(method, url)
            .build()
            .map_err(|e| CarryError::Internal(anyhow::anyhow!("raw S3 request: {e}")))?;
        object_store::aws::AwsAuthorizer::new(&cred, "s3", &self.region).authorize(&mut req, None);
        let resp = self
            .http
            .execute(req)
            .await
            .map_err(|e| classify(format!("raw S3 request: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            Ok(text)
        } else {
            let code = xml_tag(&text, "Code").unwrap_or_default();
            let code = if code.is_empty() && status.as_u16() == 501 {
                "NotImplemented".to_string()
            } else {
                code
            };
            Err(classify(format!("S3 {} {code}", status.as_u16())))
        }
    }
}

fn xml_tag(s: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = s.find(&open)? + open.len();
    let b = s[a..].find(&close)? + a;
    Some(
        s[a..b]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

struct ObjVersion {
    key: String,
    id: String,
    latest: bool,
    marker: bool,
}

/// Every <Version> and <DeleteMarker> in a ListVersionsResult page.
fn parse_versions(xml: &str) -> Vec<ObjVersion> {
    let mut out = Vec::new();
    for tag in ["Version", "DeleteMarker"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let mut rest = xml;
        while let Some(i) = rest.find(&open) {
            let after = &rest[i + open.len()..];
            let Some(j) = after.find(&close) else { break };
            let item = &after[..j];
            if let (Some(key), Some(id)) = (xml_tag(item, "Key"), xml_tag(item, "VersionId")) {
                out.push(ObjVersion {
                    key,
                    id,
                    latest: xml_tag(item, "IsLatest").as_deref() == Some("true"),
                    marker: tag == "DeleteMarker",
                });
            }
            rest = &after[j + close.len()..];
        }
    }
    out
}

fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(b as char)
            }
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

fn enc_path(key: &str) -> String {
    key.split('/').map(enc).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url() {
        let c = StoreConfig::from_repo_url("s3://b/a/b/").unwrap();
        assert_eq!((c.bucket.as_str(), c.prefix.as_str()), ("b", "a/b"));
        let c = StoreConfig::from_repo_url("s3://b").unwrap();
        assert_eq!(c.prefix, "");
        assert!(StoreConfig::from_repo_url("http://x").is_err());
    }

    #[test]
    fn unquoted_etags() {
        assert_eq!(unquoted("\"abc\""), Some("abc"));
        assert_eq!(unquoted("abc"), None);
        assert_eq!(unquoted("W/\"abc\""), None);
        assert_eq!(unquoted("\"\""), None);
        assert_eq!(unquoted("\""), None);
    }

    /// Hetzner Object Storage as seen on 2026-12-21: etags come back quoted, a quoted
    /// `If-Match` is always refused, the bare etag is honoured.
    #[derive(Debug)]
    struct BareIfMatch(object_store::memory::InMemory);

    impl std::fmt::Display for BareIfMatch {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("BareIfMatch")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for BareIfMatch {
        async fn put_opts(
            &self,
            location: &object_store::path::Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            if let PutMode::Update(v) = &opts.mode {
                if v.e_tag.as_deref().is_some_and(|e| e.starts_with('"')) {
                    return Err(object_store::Error::Precondition {
                        path: location.to_string(),
                        source: "quoted If-Match".into(),
                    });
                }
            }
            let mut r = self.0.put_opts(location, payload, opts).await?;
            r.e_tag = r.e_tag.map(|e| format!("\"{e}\""));
            Ok(r)
        }
        async fn put_multipart_opts(
            &self,
            location: &object_store::path::Path,
            opts: object_store::PutMultipartOpts,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.0.put_multipart_opts(location, opts).await
        }
        async fn get_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            let mut r = self.0.get_opts(location, options).await?;
            r.meta.e_tag = r.meta.e_tag.map(|e| format!("\"{e}\""));
            Ok(r)
        }
        async fn delete(&self, location: &object_store::path::Path) -> object_store::Result<()> {
            self.0.delete(location).await
        }
        fn list(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> futures::stream::BoxStream<'_, object_store::Result<object_store::ObjectMeta>>
        {
            self.0.list(prefix)
        }
        async fn list_with_delimiter(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.0.list_with_delimiter(prefix).await
        }
        async fn copy(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
        ) -> object_store::Result<()> {
            self.0.copy(from, to).await
        }
        async fn copy_if_not_exists(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
        ) -> object_store::Result<()> {
            self.0.copy_if_not_exists(from, to).await
        }
    }

    #[tokio::test]
    async fn if_match_on_a_store_that_refuses_quoted_etags() {
        let s = Store::from_object_store(
            Arc::new(BareIfMatch(object_store::memory::InMemory::new())),
            "p",
        );
        assert!(s
            .put_if_absent("k", Bytes::from_static(b"1"))
            .await
            .unwrap());
        let (_, e1) = s.get_with_etag("k").await.unwrap().unwrap();
        assert!(e1.starts_with('"'));
        let e2 = s
            .put_if_match("k", Bytes::from_static(b"2"), &e1)
            .await
            .unwrap();
        assert_ne!(e1, e2);
        // A stale etag is still a conflict, and writes nothing.
        assert!(matches!(
            s.put_if_match("k", Bytes::from_static(b"3"), &e1).await,
            Err(CarryError::Conflict(_))
        ));
        let mut v = Vec::new();
        s.get_to("k", &mut v).await.unwrap();
        assert_eq!(v, b"2");
    }

    #[test]
    fn classify_errors() {
        assert_eq!(classify("HTTP 403 Forbidden".into()).code(), "refused");
        assert_eq!(
            classify("error sending request for url".into()).code(),
            "unreachable"
        );
    }

    #[tokio::test]
    async fn in_memory_conditional() {
        let s = Store::from_object_store(Arc::new(object_store::memory::InMemory::new()), "p");
        assert!(s
            .put_if_absent("k", Bytes::from_static(b"1"))
            .await
            .unwrap());
        assert!(!s
            .put_if_absent("k", Bytes::from_static(b"2"))
            .await
            .unwrap());
        let (_, e) = s.get_with_etag("k").await.unwrap().unwrap();
        let e2 = s
            .put_if_match("k", Bytes::from_static(b"3"), &e)
            .await
            .unwrap();
        assert!(matches!(
            s.put_if_match("k", Bytes::from_static(b"4"), &e).await,
            Err(CarryError::Conflict(_))
        ));
        assert_ne!(e, e2);
        assert_eq!(s.list("").await.unwrap(), vec!["k".to_string()]);
        let mut v = Vec::new();
        s.get_to("k", &mut v).await.unwrap();
        assert_eq!(v, b"3");
    }
}
