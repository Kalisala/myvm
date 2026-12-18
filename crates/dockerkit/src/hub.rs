//! Direct Docker Hub v2 API client and local cache so the container menu stays up to date with
//! Docker Hub — even before the local Docker VM engine is started.
//!
//! Fetches:
//! - Official Docker Hub images (`GET /v2/repositories/library/?ordering=pull_count`), cached on
//!   disk in `<myvm-home>/docker-hub-cache.json` with a sync timestamp.
//! - Live repository search (`GET /v2/search/repositories/?query=...`).
//! - Recent tags and compressed `linux/amd64` sizes (`GET /v2/repositories/<ns>/<repo>/tags/`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const CACHE_FILE: &str = "docker-hub-cache.json";
const HUB_BASE: &str = "https://hub.docker.com/v2";
/// Cached official catalogue is refreshed in the background after six hours.
pub const CACHE_TTL_SECS: u64 = 6 * 60 * 60;
/// Number of official images fetched from Docker Hub.
pub const DEFAULT_CATALOG_LIMIT: usize = 50;

/// One repository entry from Docker Hub (official catalogue or search result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubRepo {
    /// Repository name (`nginx` for official library images, `owner/repo` otherwise).
    pub name: String,
    pub description: String,
    pub stars: u64,
    pub pulls: u64,
    pub official: bool,
    /// ISO-8601 timestamp from Docker Hub (empty when not returned by search).
    pub last_updated: String,
    /// Mapped MyVM category (`Web`, `Programming`, `Databases`, `Tools`, `Linux`, or `Other`).
    pub category: String,
}

/// One tag entry from Docker Hub's tags endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubTag {
    pub name: String,
    /// Compressed download size in bytes (`linux/amd64` when available, else `full_size`).
    pub size_bytes: u64,
    pub last_updated: String,
}

/// Persisted snapshot of Docker Hub's official catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HubCatalogCache {
    /// Unix epoch seconds when the catalogue was synced.
    pub fetched_at: u64,
    pub official: Vec<HubRepo>,
}

impl HubCatalogCache {
    /// Load the cache from `path`, returning `None` if missing or invalid.
    pub fn load(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let cache: Self = serde_json::from_str(&text).ok()?;
        (!cache.official.is_empty()).then_some(cache)
    }

    /// Persist the cache to `path`.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| format!("encode hub cache: {e}"))?;
        fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// Seconds since this cache was fetched.
    pub fn age_secs(&self, now_unix: u64) -> u64 {
        now_unix.saturating_sub(self.fetched_at)
    }

    /// Whether the cache is older than [`CACHE_TTL_SECS`] (or empty).
    pub fn is_stale(&self, now_unix: u64) -> bool {
        self.official.is_empty() || self.age_secs(now_unix) >= CACHE_TTL_SECS
    }

    /// Find an official repository by short name (e.g. `"nginx"`).
    pub fn find(&self, repo_name: &str) -> Option<&HubRepo> {
        self.official.iter().find(|r| r.name == repo_name)
    }
}

/// Cache location next to `manager.toml` (`<myvm-home>/docker-hub-cache.json`).
pub fn cache_path(vms_dir: &Path) -> PathBuf {
    vms_dir.parent().unwrap_or(vms_dir).join(CACHE_FILE)
}

/// The catalogue cache file inside `dir`, for hosts with no manager folder (the Linux dock keeps its cache
/// in its own cache folder).
pub fn cache_file_in(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

/// Current Unix timestamp in seconds.
pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn hub_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .build(),
    )
}

fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Extract `(namespace, repo)` for a Docker Hub image reference, returning `None` for third-party
/// registries such as `quay.io/...` or `ghcr.io/...`.
pub fn docker_hub_repo(image: &str) -> Option<(String, String)> {
    let trimmed = image.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_digest = trimmed.split('@').next().unwrap_or(trimmed);
    let without_tag = match without_digest.rsplit_once(':') {
        Some((before, after)) if !after.contains('/') => before,
        _ => without_digest,
    };
    let mut parts = without_tag.split('/');
    let first = parts.next()?;
    let second = parts.next();
    if parts.next().is_some() {
        // Explicit registry prefix (e.g. `quay.io/jupyter/base-notebook` or `docker.io/library/nginx`).
        if matches!(first, "docker.io" | "index.docker.io" | "registry-1.docker.io") {
            let mut rest = without_tag.split('/').skip(1);
            let ns = rest.next()?;
            let repo = rest.next()?;
            return Some((ns.to_owned(), repo.to_owned()));
        }
        return None;
    }
    match second {
        None => Some(("library".to_owned(), first.to_owned())),
        Some(repo) => {
            if first.contains('.') || first.contains(':') || first == "localhost" {
                None
            } else {
                Some((first.to_owned(), repo.to_owned()))
            }
        }
    }
}

/// Short display key for matching a template image against `HubCatalogCache::official`.
pub fn official_repo_key(image: &str) -> Option<String> {
    let (ns, repo) = docker_hub_repo(image)?;
    (ns == "library").then_some(repo)
}

/// Map Docker Hub's category list onto MyVM's gallery categories.
fn map_category(slugs: &[&str], name: &str) -> &'static str {
    for &slug in slugs {
        match slug {
            "web-servers" | "web-analytics" | "content-management-system" => return "Web",
            "databases-and-storage" | "database" => return "Databases",
            "languages-and-frameworks" | "programming-languages" | "application-frameworks" => return "Programming",
            "operating-systems" | "base-images" => return "Linux",
            "developer-tools" | "devops" | "monitoring-and-observability" | "messaging-services"
            | "networking" | "security" | "integration-and-delivery" | "api-management" => return "Tools",
            _ => {}
        }
    }
    match name {
        "nginx" | "httpd" | "caddy" | "traefik" | "haproxy" | "wordpress" | "ghost" => "Web",
        "postgres" | "mysql" | "mariadb" | "redis" | "mongo" | "memcached" | "cassandra" | "influxdb" => "Databases",
        "python" | "node" | "golang" | "rust" | "ruby" | "php" | "openjdk" | "eclipse-temurin" | "dotnet" => {
            "Programming"
        }
        "alpine" | "ubuntu" | "debian" | "busybox" | "fedora" | "rockylinux" | "almalinux" | "archlinux" => "Linux",
        _ => "Tools",
    }
}

// ----- JSON DTOs & pure parsers ------------------------------------------------------------------

#[derive(Deserialize)]
struct OfficialListResponse {
    #[serde(default)]
    results: Vec<OfficialRepoDto>,
}

#[derive(Deserialize)]
struct OfficialRepoDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    star_count: u64,
    #[serde(default)]
    pull_count: u64,
    #[serde(default)]
    last_updated: Option<String>,
    #[serde(default)]
    categories: Vec<HubCategoryDto>,
}

#[derive(Deserialize)]
struct HubCategoryDto {
    #[serde(default)]
    slug: String,
}

#[derive(Deserialize)]
struct SearchListResponse {
    #[serde(default)]
    results: Vec<SearchRepoDto>,
}

#[derive(Deserialize)]
struct SearchRepoDto {
    #[serde(default)]
    repo_name: String,
    #[serde(default)]
    short_description: Option<String>,
    #[serde(default)]
    star_count: u64,
    #[serde(default)]
    pull_count: u64,
    #[serde(default)]
    is_official: bool,
}

#[derive(Deserialize)]
struct TagListResponse {
    #[serde(default)]
    results: Vec<TagDto>,
}

#[derive(Deserialize)]
struct TagDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    full_size: u64,
    #[serde(default)]
    last_updated: Option<String>,
    #[serde(default)]
    images: Vec<TagImageDto>,
}

#[derive(Deserialize)]
struct TagImageDto {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    size: u64,
}

/// Parse the JSON reply of `GET /v2/repositories/library/`.
pub fn parse_official_response(body: &str) -> Result<Vec<HubRepo>, String> {
    let parsed: OfficialListResponse =
        serde_json::from_str(body).map_err(|e| format!("Docker Hub catalogue JSON: {e}"))?;
    Ok(parsed
        .results
        .into_iter()
        .filter(|r| !r.name.is_empty())
        .map(|r| {
            let slugs: Vec<&str> = r.categories.iter().map(|c| c.slug.as_str()).collect();
            let category = map_category(&slugs, &r.name).to_owned();
            HubRepo {
                name: r.name,
                description: r.description.unwrap_or_default().trim().to_owned(),
                stars: r.star_count,
                pulls: r.pull_count,
                official: true,
                last_updated: r.last_updated.unwrap_or_default(),
                category,
            }
        })
        .collect())
}

/// Parse the JSON reply of `GET /v2/search/repositories/`.
pub fn parse_search_response(body: &str) -> Result<Vec<HubRepo>, String> {
    let parsed: SearchListResponse =
        serde_json::from_str(body).map_err(|e| format!("Docker Hub search JSON: {e}"))?;
    Ok(parsed
        .results
        .into_iter()
        .filter(|r| !r.repo_name.is_empty())
        .map(|r| {
            let category = map_category(&[], &r.repo_name).to_owned();
            HubRepo {
                name: r.repo_name,
                description: r.short_description.unwrap_or_default().trim().to_owned(),
                stars: r.star_count,
                pulls: r.pull_count,
                official: r.is_official,
                last_updated: String::new(),
                category,
            }
        })
        .collect())
}

/// Parse the JSON reply of `GET /v2/repositories/<ns>/<repo>/tags/`.
pub fn parse_tags_response(body: &str) -> Result<Vec<HubTag>, String> {
    let parsed: TagListResponse = serde_json::from_str(body).map_err(|e| format!("Docker Hub tags JSON: {e}"))?;
    Ok(parsed
        .results
        .into_iter()
        .filter(|t| !t.name.is_empty())
        .map(|t| {
            let amd64_size = t
                .images
                .iter()
                .find(|img| img.os == "linux" && img.architecture == "amd64" && img.size > 0)
                .map(|img| img.size);
            HubTag {
                name: t.name,
                size_bytes: amd64_size.unwrap_or(t.full_size),
                last_updated: t.last_updated.unwrap_or_default(),
            }
        })
        .collect())
}

// ----- Network calls -----------------------------------------------------------------------------

fn http_get_text(url: &str) -> Result<String, String> {
    let agent = hub_agent();
    let mut resp = agent
        .get(url)
        .header("User-Agent", "myvm")
        .header("Accept", "application/json")
        .call()
        .map_err(|e| format!("Docker Hub request failed: {e}"))?;
    resp.body_mut()
        .read_to_string()
        .map_err(|e| format!("Docker Hub read failed: {e}"))
}

/// Fetch the top `limit` official repositories from Docker Hub (`library` namespace).
pub fn fetch_official_catalog(limit: usize) -> Result<HubCatalogCache, String> {
    let url = format!("{HUB_BASE}/repositories/library/?page_size={limit}&ordering=pull_count");
    let body = http_get_text(&url)?;
    let official = parse_official_response(&body)?;
    Ok(HubCatalogCache { fetched_at: now_unix(), official })
}

/// Search Docker Hub repositories directly over HTTPS (works even when the local engine is stopped).
pub fn search_hub(query: &str, limit: usize) -> Result<Vec<HubRepo>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("{HUB_BASE}/search/repositories/?query={}&page_size={limit}", encode_query(trimmed));
    let body = http_get_text(&url)?;
    parse_search_response(&body)
}

/// Fetch the most recently updated tags for a Docker Hub image reference.
/// Returns an empty list for non-Docker-Hub registries.
pub fn fetch_repo_tags(image: &str, limit: usize) -> Result<Vec<HubTag>, String> {
    let Some((ns, repo)) = docker_hub_repo(image) else {
        return Ok(Vec::new());
    };
    let url = format!(
        "{HUB_BASE}/repositories/{}/{}/tags/?page_size={limit}&ordering=last_updated",
        encode_query(&ns),
        encode_query(&repo)
    );
    let body = http_get_text(&url)?;
    parse_tags_response(&body)
}

// ----- Display helpers ---------------------------------------------------------------------------

/// Format large counts compactly (`13735729588` -> `"13.7B"`, `21449` -> `"21.4k"`, `512` -> `"512"`).
pub fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Extract the `YYYY-MM-DD` date prefix from an ISO-8601 timestamp.
pub fn short_date(iso: &str) -> Option<&str> {
    let prefix = iso.get(..10)?;
    (prefix.len() == 10 && prefix.as_bytes()[4] == b'-' && prefix.as_bytes()[7] == b'-').then_some(prefix)
}

/// Format a byte count as a compact MB size (`28_791_893` -> `"27 MB"`, small non-zero -> `"< 1 MB"`).
pub fn format_mb(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let mb = bytes >> 20;
    if mb == 0 { "< 1 MB".to_owned() } else { format!("{mb} MB") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_hub_repo_handles_official_namespaced_and_third_party_images() {
        assert_eq!(docker_hub_repo("nginx:alpine"), Some(("library".into(), "nginx".into())));
        assert_eq!(docker_hub_repo("postgres"), Some(("library".into(), "postgres".into())));
        assert_eq!(
            docker_hub_repo("codercom/code-server:latest"),
            Some(("codercom".into(), "code-server".into()))
        );
        assert_eq!(
            docker_hub_repo("docker.io/library/redis:alpine"),
            Some(("library".into(), "redis".into()))
        );
        assert_eq!(docker_hub_repo("quay.io/jupyter/base-notebook:latest"), None);
        assert_eq!(docker_hub_repo("ghcr.io/org/app:v1"), None);
        assert_eq!(official_repo_key("nginx:alpine").as_deref(), Some("nginx"));
        assert_eq!(official_repo_key("codercom/code-server:latest"), None);
    }

    #[test]
    fn official_response_parses_repos_and_maps_categories() {
        let json = r#"{
            "results": [
                {
                    "name": "nginx",
                    "description": "Official build of Nginx.",
                    "star_count": 21449,
                    "pull_count": 13735729588,
                    "last_updated": "2026-12-14T19:52:22.854967Z",
                    "categories": [{"name": "Web servers", "slug": "web-servers"}]
                },
                {
                    "name": "postgres",
                    "description": "PostgreSQL database.",
                    "star_count": 15073,
                    "pull_count": 13321161976,
                    "last_updated": "2026-12-16T10:09:50Z",
                    "categories": [{"name": "Databases & storage", "slug": "databases-and-storage"}]
                }
            ]
        }"#;
        let repos = parse_official_response(json).unwrap();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].name, "nginx");
        assert_eq!(repos[0].category, "Web");
        assert!(repos[0].official);
        assert_eq!(short_date(&repos[0].last_updated), Some("2026-12-14"));
        assert_eq!(repos[1].category, "Databases");
    }

    #[test]
    fn search_and_tags_responses_parse_cleanly() {
        let search_json = r#"{
            "results": [
                {
                    "repo_name": "postgres",
                    "short_description": "The PostgreSQL database.",
                    "star_count": 15074,
                    "pull_count": 13291015139,
                    "is_official": true
                }
            ]
        }"#;
        let hits = parse_search_response(search_json).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "postgres");
        assert!(hits[0].official);
        assert_eq!(hits[0].stars, 15074);

        let tags_json = r#"{
            "results": [
                {
                    "name": "alpine",
                    "full_size": 30000000,
                    "last_updated": "2026-12-14T01:51:32Z",
                    "images": [
                        {"os": "linux", "architecture": "arm64", "size": 29017756},
                        {"os": "linux", "architecture": "amd64", "size": 28791893}
                    ]
                }
            ]
        }"#;
        let tags = parse_tags_response(tags_json).unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "alpine");
        assert_eq!(tags[0].size_bytes, 28_791_893);
    }

    #[test]
    fn cache_round_trips_and_reports_staleness() {
        let dir = std::env::temp_dir().join(format!("myvm-hub-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join(CACHE_FILE);
        let cache = HubCatalogCache {
            fetched_at: 1_700_000_000,
            official: vec![HubRepo {
                name: "alpine".into(),
                description: "Minimal Alpine Linux.".into(),
                stars: 11500,
                pulls: 12_000_000_000,
                official: true,
                last_updated: "2026-12-16T05:24:35Z".into(),
                category: "Linux".into(),
            }],
        };
        cache.save(&path).unwrap();
        let loaded = HubCatalogCache::load(&path).unwrap();
        assert_eq!(loaded, cache);
        assert!(!loaded.is_stale(1_700_000_000 + 60));
        assert!(loaded.is_stale(1_700_000_000 + CACHE_TTL_SECS));
        assert_eq!(loaded.find("alpine").unwrap().stars, 11500);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_counts_and_dates_format_cleanly() {
        assert_eq!(format_compact_count(42), "42");
        assert_eq!(format_compact_count(21_449), "21.4k");
        assert_eq!(format_compact_count(12_500_000), "12.5M");
        assert_eq!(format_compact_count(13_735_729_588), "13.7B");
        assert_eq!(short_date("2026-12-14T19:52:22Z"), Some("2026-12-14"));
        assert_eq!(short_date(""), None);
        assert_eq!(format_mb(28_791_893), "27 MB");
        assert_eq!(format_mb(500_000), "< 1 MB");
    }
}
