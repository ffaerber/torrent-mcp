//! Torrent search. torrent-mcp queries the indexers itself, so the searches
//! leave through the VPN like all other traffic. The HTTP client is bound to
//! the tunnel device as well.
//!
//! Providers:
//! - apibay: The Pirate Bay's JSON API, all categories.
//! - yts: movies only, with quality and codec per torrent.

use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

pub const PROVIDERS: &[&str] = &["apibay", "yts"];

/// The providers to search, from SEARCH_PROVIDERS: unset means all of them,
/// empty or "none" means no search at all.
pub fn enabled(setting: Option<&str>) -> Result<Vec<String>, String> {
    let Some(s) = setting else {
        return Ok(PROVIDERS.iter().map(|p| p.to_string()).collect());
    };
    if s.trim().eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut out: Vec<String> = Vec::new();
    for name in s.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()) {
        if !PROVIDERS.contains(&name.as_str()) {
            return Err(format!("unknown provider {name:?}; known: {}", PROVIDERS.join(", ")));
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

/// Well-known open trackers, added to magnets built from a bare info hash
/// (DHT finds peers without them too, just slower).
const TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://open.demonii.com:1337/announce",
];

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct Hit {
    pub provider: &'static str,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub leechers: u64,
    pub info_hash: String,
    /// Pass this to `add`.
    pub magnet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
    /// Unix seconds, when the provider says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
}

pub fn magnet(hash: &str, name: &str) -> String {
    let mut m = format!("magnet:?xt=urn:btih:{}", hash.to_ascii_lowercase());
    m.push_str("&dn=");
    m.extend(url::form_urlencoded::byte_serialize(name.as_bytes()));
    for t in TRACKERS {
        m.push_str("&tr=");
        m.extend(url::form_urlencoded::byte_serialize(t.as_bytes()));
    }
    m
}

fn num(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn is_hash(h: &str) -> bool {
    h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) && h.bytes().any(|b| b != b'0')
}

/// TPB category codes, by their first digit: 1 audio, 2 video, 3 applications, 4 games, 5 porn, 6 other.
fn apibay_category(code: u64) -> &'static str {
    match code {
        201 | 207 | 211 => "movies",
        205 | 208 | 212 => "tv",
        100..=199 => "audio",
        200..=299 => "video",
        300..=399 => "applications",
        400..=499 => "games",
        500..=599 => "porn",
        _ => "other",
    }
}

/// apibay answers a list; "no results" is one entry with id 0 and an all-zero hash.
pub fn parse_apibay(body: &Value) -> Vec<Hit> {
    body.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let hash = r["info_hash"].as_str()?.trim();
            if !is_hash(hash) {
                return None;
            }
            let name = text(&r["name"])?;
            Some(Hit {
                provider: "apibay",
                magnet: magnet(hash, &name),
                size_bytes: num(&r["size"]),
                seeders: num(&r["seeders"]),
                leechers: num(&r["leechers"]),
                info_hash: hash.to_ascii_lowercase(),
                category: Some(apibay_category(num(&r["category"])).into()),
                imdb: text(&r["imdb"]),
                added: Some(num(&r["added"])).filter(|a| *a > 0),
                name,
            })
        })
        .collect()
}

/// YTS answers movies, each with a torrent per quality.
pub fn parse_yts(body: &Value) -> Vec<Hit> {
    let movies = body["data"]["movies"].as_array().into_iter().flatten();
    movies
        .flat_map(|m| {
            let title = text(&m["title_long"]).or_else(|| text(&m["title"])).unwrap_or_default();
            let imdb = text(&m["imdb_code"]);
            m["torrents"].as_array().into_iter().flatten().filter_map(move |t| {
                let hash = t["hash"].as_str()?.trim();
                if !is_hash(hash) || title.is_empty() {
                    return None;
                }
                let detail: Vec<_> = ["quality", "type", "video_codec"].iter().filter_map(|k| text(&t[*k])).collect();
                let name = format!("{title} [{}] [YTS]", detail.join(" "));
                Some(Hit {
                    provider: "yts",
                    magnet: magnet(hash, &name),
                    size_bytes: num(&t["size_bytes"]),
                    seeders: num(&t["seeds"]),
                    leechers: num(&t["peers"]),
                    info_hash: hash.to_ascii_lowercase(),
                    category: Some("movies".into()),
                    imdb: imdb.clone(),
                    added: Some(num(&t["date_uploaded_unix"])).filter(|a| *a > 0),
                    name,
                })
            })
        })
        .collect()
}

pub struct Search {
    http: reqwest::Client,
    apibay: String,
    yts: String,
    /// The providers that may be searched; none: there is no search tool.
    pub providers: Vec<String>,
}

impl Search {
    pub fn new(
        bind_device: Option<&str>,
        apibay: String,
        yts: String,
        providers: Vec<String>,
    ) -> anyhow::Result<Search> {
        let mut b = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("torrent-mcp/", env!("CARGO_PKG_VERSION")));
        if let Some(dev) = bind_device {
            b = b.interface(dev);
        }
        Ok(Search {
            http: b.build()?,
            apibay: apibay.trim_end_matches('/').into(),
            yts: yts.trim_end_matches('/').into(),
            providers,
        })
    }

    async fn get(&self, url: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let resp = self.http.get(url).query(query).send().await.map_err(|e| format!("{e:#}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        resp.json().await.map_err(|e| format!("bad answer: {e}"))
    }

    async fn one(&self, provider: &str, query: &str) -> Result<Vec<Hit>, String> {
        if !self.providers.iter().any(|p| p == provider) {
            return Err(format!("not searched here; available: {}", self.providers.join(", ")));
        }
        match provider {
            "apibay" => Ok(parse_apibay(&self.get(&format!("{}/q.php", self.apibay), &[("q", query)]).await?)),
            "yts" => Ok(parse_yts(
                &self
                    .get(&format!("{}/api/v2/list_movies.json", self.yts), &[("query_term", query), ("limit", "20")])
                    .await?,
            )),
            other => Err(format!("unknown provider {other:?}; known: {}", PROVIDERS.join(", "))),
        }
    }

    /// Queries the providers at once. One failing provider doesn't fail the
    /// search; its error comes back next to the other providers' hits.
    pub async fn run(&self, query: &str, providers: &[String], limit: usize) -> (Vec<Hit>, Vec<String>) {
        let answers = futures::future::join_all(providers.iter().map(|p| self.one(p, query))).await;
        let mut hits = Vec::new();
        let mut errors = Vec::new();
        for (p, a) in providers.iter().zip(answers) {
            match a {
                Ok(h) => hits.extend(h),
                Err(e) => errors.push(format!("{p}: {e}")),
            }
        }
        (rank(hits, limit), errors)
    }
}

/// Best-seeded first, one hit per info hash.
pub fn rank(mut hits: Vec<Hit>, limit: usize) -> Vec<Hit> {
    hits.sort_by(|a, b| b.seeders.cmp(&a.seeders).then(b.leechers.cmp(&a.leechers)));
    let mut seen = std::collections::HashSet::new();
    hits.retain(|h| seen.insert(h.info_hash.clone()));
    hits.truncate(limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const H1: &str = "08ADA5A7A6183AAE1E09D831DF6748D566095A10";
    const H2: &str = "c9e15763f722f23e98a29decdfae341b98d53056";

    #[test]
    fn enabled_providers() {
        let of = |s| enabled(s).unwrap();
        assert_eq!(of(None), PROVIDERS);
        assert_eq!(of(Some(" YTS, yts ,")), ["yts"]);
        for off in ["", " ", "none", "None"] {
            assert!(of(Some(off)).is_empty(), "{off:?}");
        }
        assert!(enabled(Some("yts,nope")).unwrap_err().contains("nope"));
    }

    #[tokio::test]
    async fn asks_only_enabled_providers() {
        let s = Search::new(None, "http://127.0.0.1:9".into(), "http://127.0.0.1:9".into(), vec!["yts".into()]).unwrap();
        let (hits, errors) = s.run("x", &["apibay".into()], 5).await;
        assert!(hits.is_empty());
        assert_eq!(errors, ["apibay: not searched here; available: yts"]);
    }

    #[test]
    fn apibay() {
        let body = json!([
            {"id":"1","name":"Sintel 2010 1080p","info_hash":H1,"leechers":"3","seeders":"120",
             "size":"1340000000","category":"207","imdb":"tt1727587","added":"1288000000"},
            {"id":"0","name":"No results returned","info_hash":"0000000000000000000000000000000000000000",
             "leechers":"0","seeders":"0","size":"0","category":"0"}
        ]);
        let hits = parse_apibay(&body);
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!((h.seeders, h.leechers, h.size_bytes), (120, 3, 1_340_000_000));
        assert_eq!(h.info_hash, H1.to_ascii_lowercase());
        assert_eq!(h.category.as_deref(), Some("movies"));
        assert_eq!(h.imdb.as_deref(), Some("tt1727587"));
        assert!(h.magnet.starts_with("magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel+2010+1080p&tr=udp"));
        assert!(parse_apibay(&json!({"error": "x"})).is_empty());
    }

    #[test]
    fn yts() {
        let body = json!({"status":"ok","data":{"movie_count":1,"movies":[
            {"title":"Sintel","title_long":"Sintel (2010)","imdb_code":"tt1727587","torrents":[
                {"hash":H1,"quality":"720p","type":"web","video_codec":"x264","seeds":10,"peers":2,"size_bytes":700000000},
                {"hash":H2,"quality":"1080p","type":"web","video_codec":"x265","seeds":30,"peers":1,"size_bytes":1400000000}
            ]}]}});
        let hits = parse_yts(&body);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].name, "Sintel (2010) [1080p web x265] [YTS]");
        assert_eq!(hits[1].seeders, 30);
        assert!(parse_yts(&json!({"status":"ok","data":{"movie_count":0}})).is_empty());
    }

    #[test]
    fn ranks_and_dedups() {
        let mut a = parse_yts(&json!({"data":{"movies":[{"title":"X","torrents":[
            {"hash":H1,"quality":"720p","seeds":10},{"hash":H2,"quality":"1080p","seeds":30}]}]}}));
        let mut dup = a[0].clone();
        dup.provider = "apibay";
        dup.seeders = 5;
        a.push(dup);
        let r = rank(a, 10);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].seeders, 30);
        assert_eq!(rank(r, 1).len(), 1);
    }
}
