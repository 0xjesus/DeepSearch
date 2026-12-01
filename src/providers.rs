#[path = "public_sources.rs"]
pub mod public_sources;
use reqwest::Method;
use serde_json::{json, Value};
use url::Url;

#[derive(Default)]
pub struct SiteFilter {
    include: Vec<Url>,
    exclude: Vec<Url>,
    required: Option<Url>,
    invalid: bool,
}
fn site_operators() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"(?i)(?:^|[\s(])(-?)site:("[^"]+"|[^\s)]+)"#).unwrap())
}
fn site_url(raw: &str) -> Option<Url> {
    let raw = raw.trim().trim_matches('"');
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let value = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}
fn site_matches(site: &Url, url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_end_matches('.');
    let domain = site.host_str().unwrap_or("").trim_end_matches('.');
    let path = site.path().trim_end_matches('/');
    (host == domain || host.ends_with(&format!(".{domain}")))
        && (path.is_empty() || url.path() == path || url.path().starts_with(&format!("{path}/")))
}
impl SiteFilter {
    pub fn new(query: &str, site: Option<&str>) -> Self {
        let mut filter = Self::default();
        for c in site_operators().captures_iter(query) {
            match site_url(&c[2]) {
                Some(url) if &c[1] == "-" => filter.exclude.push(url),
                Some(url) => filter.include.push(url),
                None => filter.invalid = true,
            }
        }
        if let Some(site) = site.filter(|s| !s.trim().is_empty()) {
            filter.required = site_url(site);
            filter.invalid |= filter.required.is_none();
        }
        filter
    }
    pub fn allows(&self, raw: &str) -> bool {
        let Ok(url) = Url::parse(raw) else {
            return false;
        };
        !self.invalid
            && matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && self
                .required
                .as_ref()
                .is_none_or(|site| site_matches(site, &url))
            && (self.include.is_empty() || self.include.iter().any(|site| site_matches(site, &url)))
            && !self.exclude.iter().any(|site| site_matches(site, &url))
    }

}

pub const NAMES: [&str; 30] = [
    "searxng",
    "searxtor",
    "freeserp",
    "github",
    "mwmbl",
    "wiby",
    "crossref",
    "europepmc",
    "wikipedia",
    "openlibrary",
    "hackernews",
    "stackexchange",
    "internetarchive",
    "datacite",
    "hal",
    "zenodo",
    "inspirehep",
    "plos",
    "clinicaltrials",
    "doaj",
    "openaire",
    "npm",
    "crates",
    "nuget",
    "worldbankdocs",
    "nasa",
    "wikisource",
    "wikibooks",
    "wikivoyage",
    "wikiquote",
];
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
}
pub fn trim(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
pub fn canonical_url(s: &str) -> Option<String> {
    let s = s.trim();
    // "http:///go/x" has an empty authority, but the URL parser turns the
    // first path segment into the host; refuse it before parsing.
    if s.split_once("://").is_some_and(|(_, rest)| rest.starts_with('/')) {
        return None;
    }
    let mut u = Url::parse(s).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    // A public site has a dotted name or an IP address; a single label
    // such as "go" or "intranet" is not a result anyone can open.
    match u.host()? {
        url::Host::Domain(d) if !d.trim_end_matches('.').contains('.') => return None,
        _ => {}
    }
    let host = u.host_str()?.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    u.set_host(Some(host)).ok()?;
    u.set_scheme("https").ok()?;
    u.set_fragment(None);
    let path = u.path().trim_end_matches('/').to_owned();
    let tracking = regex::Regex::new(
        r"^(utm_[a-z_]*|fbclid|gclid|dclid|msclkid|mc_[a-z]+|igshid|ref|ref_src|si|_ga)$",
    )
    .ok()?;
    let mut pairs: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !tracking.is_match(&k.to_lowercase()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    let authority = &u[url::Position::BeforeUsername..url::Position::AfterPort];
    Some(format!(
        "https://{authority}{path}{}",
        if query.is_empty() {
            String::new()
        } else {
            format!("?{query}")
        }
    ))
}
fn endpoint(cfg: &Value, default: &str, path: &str) -> String {
    format!(
        "{}{path}",
        cfg["base_url"]
            .as_str()
            .unwrap_or(default)
            .trim_end_matches('/')
    )
}
pub fn build(
    name: &str,
    cfg: &Value,
    query: &str,
    limit: usize,
    opts: &Value,
) -> Result<Request, String> {
    if public_sources::NAMES.contains(&name) {
        return public_sources::build(name, cfg, query, limit, opts);
    }
    let key = cfg["key"].as_str().unwrap_or("");
    let mode = opts["mode"].as_str().unwrap_or("web");
    let query = if let Some(site) = opts["site"].as_str().filter(|s| !s.is_empty()) {
        format!("{query} site:{site}")
    } else {
        query.to_owned()
    };
    let mut r = Request {
        method: Method::GET,
        url: String::new(),
        headers: vec![],
        body: None,
    };
    match name {
        "mwmbl" | "wiby" => {
            if !cfg.is_object() {
                return Err(format!("{name} sin configurar"));
            }
            if mode == "news" || !opts["freshness"].is_null() {
                return Err(format!("{name} no admite noticias ni filtros temporales"));
            }
            let (base, path) = if name == "mwmbl" {
                ("https://api.mwmbl.org", "/api/v2/search/")
            } else {
                ("https://wiby.me", "/json/")
            };
            let mut u = Url::parse(&endpoint(cfg, base, path)).map_err(|_| "URL invalida")?;
            u.query_pairs_mut().append_pair("q", &query);
            r.url = u.into();
        }
        "freeserp" => {
            if !cfg.is_object() {
                return Err("freeserp sin configurar".into());
            }
            let mut u = Url::parse(&endpoint(cfg, "https://freeserp.ai", "/api.php"))
                .map_err(|_| "URL invalida")?;
            // FreeSerp asks callers to identify themselves so it can ask them
            // to slow down instead of blocking them.
            u.query_pairs_mut()
                .append_pair("q", &query)
                .append_pair("index", "web")
                .append_pair("size", &limit.clamp(1, 50).to_string())
                .append_pair("agent", "deepsearch-selfhosted");
            if let Some(lang) = opts["lang"].as_str().filter(|s| !s.is_empty()) {
                u.query_pairs_mut().append_pair("lang", lang);
            }
            if mode == "news" || !opts["freshness"].is_null() {
                u.query_pairs_mut()
                    .append_pair("fresh", "1")
                    .append_pair("sort", "fresh");
            }
            r.url = u.into();
        }
        "searxng" | "searxtor" => {
            r.url = format!(
                "{}/search",
                cfg["base_url"]
                    .as_str()
                    .or(cfg["url"].as_str())
                    .unwrap_or("http://127.0.0.1:8888")
                    .trim_end_matches('/')
            );
            let mut u = Url::parse(&r.url).map_err(|_| "URL invalida")?;
            u.query_pairs_mut()
                .append_pair("q", &query)
                .append_pair("format", "json");
            // searxtor is the same SearXNG, asked only for the engines that
            // leave through Tor (categories "tor" and "tor_news").
            let category = match (name, mode == "news") {
                ("searxng", false) => None,
                ("searxng", true) => Some("news"),
                (_, false) => Some("tor"),
                (_, true) => Some("tor_news"),
            };
            if let Some(category) = category {
                u.query_pairs_mut().append_pair("categories", category);
            }
            if let Some(lang) = opts["lang"].as_str().filter(|s| !s.is_empty()) {
                u.query_pairs_mut().append_pair("language", lang);
            }
            if let Some(freshness) = opts["freshness"].as_str() {
                u.query_pairs_mut().append_pair("time_range", freshness);
            }
            r.url = u.into();
        }
        "github" => {
            r.url = endpoint(cfg, "https://api.github.com", "/search/repositories");
            let q = if query.contains(':') {
                query
            } else {
                format!("{query} in:name,description,topics")
            };
            let mut u = Url::parse(&r.url).map_err(|_| "URL invalida")?;
            u.query_pairs_mut()
                .append_pair("q", &q)
                .append_pair("sort", "stars")
                .append_pair("order", "desc")
                .append_pair("per_page", &limit.to_string());
            r.url = u.into();
            r.headers
                .push(("Accept".into(), "application/vnd.github+json".into()));
            if !key.is_empty() {
                r.headers
                    .push(("Authorization".into(), format!("Bearer {key}")));
            }
        }
        _ => return Err("proveedor desconocido".into()),
    }
    Ok(r)
}
pub fn classify(code: u16, payload: &Value) -> &'static str {
    match code {
        401 | 403 => "auth_failed",
        402 => "no_credit",
        429 if payload["error"]["code"] == "insufficient_quota"
            || payload["error"]["type"] == "insufficient_quota" =>
        {
            "no_credit"
        }
        429 => "rate_limited",
        _ => "http_error",
    }
}
/// SearXNG can return HTTP 200 while every upstream engine has failed.
pub fn searxng_failures(payload: &Value) -> Vec<Value> {
    payload["unresponsive_engines"].as_array().into_iter().flatten().take(64)
        .map(|row| json!({"engine":trim(row[0].as_str().unwrap_or("unknown"),80),"error":trim(row[1].as_str().unwrap_or("upstream error"),200)})).collect()
}

#[cfg(test)]
mod searx_options_tests {
    use super::*;
    #[test]
    fn free_fallback_adapters_preserve_urls_and_identify_sources() {
        let m = build("mwmbl", &json!({}), "rust async", 5, &json!({})).unwrap();
        assert!(m.url.starts_with("https://api.mwmbl.org/api/v2/search/?q="));
        assert!(m.headers.is_empty());
        let rows = normalize(
            "mwmbl",
            &json!({"results":[{"url":"https://example.org/m","title":"M","content":"Evidence"}]}),
        )
        .unwrap();
        assert_eq!(rows[0]["source"], "mwmbl");
        let w = build("wiby", &json!({}), "rust", 5, &json!({})).unwrap();
        assert!(w.url.starts_with("https://wiby.me/json/?q="));
        let rows = normalize(
            "wiby",
            &json!([{"URL":"https://example.org/w","Title":"W","Snippet":"Text"}]),
        )
        .unwrap();
        assert_eq!(rows[0]["url"], "https://example.org/w");
        assert_eq!(rows[0]["source"], "wiby");
        assert!(normalize("wiby", &json!({"error":"blocked"})).is_err());
    }
    #[test]
    fn tor_lane_and_freeserp_requests_select_their_sources() {
        let pairs = |r: Request| -> std::collections::HashMap<String, String> {
            Url::parse(&r.url).unwrap().query_pairs().into_owned().collect()
        };
        for (name, mode, category) in [
            ("searxng", "web", None),
            ("searxng", "news", Some("news")),
            ("searxtor", "web", Some("tor")),
            ("searxtor", "deep", Some("tor")),
            ("searxtor", "news", Some("tor_news")),
        ] {
            let p = pairs(build(name, &json!({}), "q", 5, &json!({"mode":mode})).unwrap());
            assert_eq!(p.get("categories").map(String::as_str), category, "{name} {mode}");
        }
        assert!(build("freeserp", &Value::Null, "q", 5, &json!({})).is_err());
        let r = build("freeserp", &json!({}), "rust async", 70, &json!({"lang":"es"})).unwrap();
        assert!(r.url.starts_with("https://freeserp.ai/api.php?"));
        let p = pairs(r);
        assert_eq!(p["q"], "rust async");
        assert_eq!(p["index"], "web");
        assert_eq!(p["size"], "50");
        assert_eq!(p["lang"], "es");
        assert_eq!(p["agent"], "deepsearch-selfhosted");
        assert!(!p.contains_key("fresh"));
        let p = pairs(build("freeserp", &json!({}), "q", 5, &json!({"mode":"news"})).unwrap());
        assert_eq!((p["fresh"].as_str(), p["sort"].as_str()), ("1", "fresh"));
        let rows = normalize(
            "freeserp",
            &json!({"ok":true,"results":[{"url":"https://example.org/f","title":"F","snippet":"Text","site":{"dr":50}}]}),
        )
        .unwrap();
        assert_eq!((rows[0]["url"].as_str(), rows[0]["snippet"].as_str()), (Some("https://example.org/f"), Some("Text")));
        assert_eq!(rows[0]["source"], "freeserp");
    }
    #[test]
    fn forwards_language_and_freshness_to_searx() {
        let r = build(
            "searxng",
            &json!({}),
            "asyncio",
            5,
            &json!({"lang":"en","freshness":"week"}),
        )
        .unwrap();
        let url = Url::parse(&r.url).unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs.get("language").map(|s| s.as_ref()), Some("en"));
        assert_eq!(pairs.get("time_range").map(|s| s.as_ref()), Some("week"));
    }
}
pub fn normalize(name: &str, payload: &Value) -> Result<Vec<Value>, String> {
    if public_sources::NAMES.contains(&name) {
        return public_sources::normalize(name, payload);
    }
    let rows = if name == "wiby" {
        payload.as_array()
    } else if name == "github" {
        payload.as_array().or_else(|| payload["items"].as_array())
    } else {
        payload["results"].as_array()
    }
    .ok_or_else(|| format!("{name}: respuesta invalida"))?;
    let mut out = vec![];
    for row in rows {
        if !row.is_object() {
            continue;
        }
        let title = if name == "wiby" {
            row["Title"].as_str()
        } else if name == "github" {
            row["fullName"].as_str().or(row["full_name"].as_str())
        } else {
            row["title"].as_str()
        }
        .unwrap_or("");
        let fallback = format!("https://github.com/{title}");
        let url = if name == "wiby" {
            row["URL"].as_str()
        } else if name == "github" {
            row["html_url"]
                .as_str()
                .or(row["url"].as_str())
                .or(if title.is_empty() {
                    None
                } else {
                    Some(fallback.as_str())
                })
        } else {
            row["url"].as_str()
        }
        .unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let snippet = if name == "wiby" {
            row["Snippet"].as_str().unwrap_or("").to_owned()
        } else if name == "github" {
            format!(
                "★{} · {}",
                row.get("stargazersCount")
                    .or(row.get("stargazers_count"))
                    .unwrap_or(&json!(0)),
                trim(row["description"].as_str().unwrap_or(""), 160)
            )
        } else {
            ["description", "content", "snippet"]
                .into_iter()
                .find_map(|k| row[k].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("")
                .into()
        };
        out.push(
            json!({"title":trim(title,120),"url":url,"snippet":trim(&snippet,240),"source":name}),
        );
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regression_grouped_site_operators_from_research_plan() {
        let query =
            "(site:farmaciasguadalajara.com OR site:fahorro.com OR site:amazon.com.mx) shampoo";
        let filter = SiteFilter::new(query, None);
        for domain in ["farmaciasguadalajara.com", "fahorro.com", "amazon.com.mx"] {
            assert!(
                filter.allows(&format!("https://www.{domain}/product")),
                "{domain}"
            );
        }
        assert!(!filter.allows("https://other.shop/product"));
    }
    #[test]
    fn canonical_dedup_tracking_retains_meaning() {
        assert_eq!(
            canonical_url("HTTP://WWW.A.com/x/?utm_source=g&id=7#part"),
            Some("https://a.com/x?id=7".into())
        );
        assert_ne!(
            canonical_url("https://a.com/x?id=7"),
            canonical_url("https://a.com/x")
        );
        assert!(canonical_url("javascript:alert(1)").is_none());
    }
    #[test]
    fn canonical_rejects_urls_without_a_real_host() {
        // A relative redirect link that reached the results as
        // "http:///go/v1/…": the URL parser reads "go" as the host.
        assert!(canonical_url("http:///go/v1/AZqdMLrLUCCTaw50MAE1s9").is_none());
        assert!(canonical_url("https:///example.com/page").is_none());
        assert!(canonical_url("https://intranet/page").is_none());
        assert!(canonical_url("https://tokio.rs/").is_some());
        assert!(canonical_url("http://93.184.215.14/page").is_some());
    }
    #[test]
    fn normalize_rest_github_prefers_web_url() {
        let rows=normalize("github",&json!({"items":[{"full_name":"a/b","url":"https://api.github.com/repos/a/b","html_url":"https://github.com/a/b","stargazers_count":12},null]})).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["url"], "https://github.com/a/b");
    }
    #[test]
    fn normalize_rejects_malformed_not_empty() {
        assert!(normalize("mwmbl", &json!({"results":"wrong"})).is_err());
    }

}

#[cfg(test)]
mod public_source_tests {
    use super::*;
    #[test]
    fn public_sources_build_bounded_keyless_requests_and_reject_time_filters() {
        for name in [
            "crossref",
            "europepmc",
            "wikipedia",
            "openlibrary",
            "hackernews",
            "stackexchange",
            "internetarchive",
            "datacite",
        ] {
            let request = build(
                name,
                &json!({}),
                "rust site:example.org -site:ads.example.org",
                50,
                &json!({"mode":"deep"}),
            );
            assert!(request.is_ok(), "{name} must support a free public search");
            let request = request.unwrap();
            assert_eq!(request.method, Method::GET);
            assert!(
                !request.url.contains("site%3A"),
                "native sources must not search domain operators"
            );
            assert!(build(name, &json!({}), "test", 3, &json!({"freshness":"week"})).is_err());
            assert!(normalize(name, &json!({"error":"unavailable"})).is_err());
        }
    }
    #[test]
    fn scholarly_and_catalog_results_preserve_provenance_and_safe_urls() {
        let fixtures = [
            (
                "crossref",
                json!({"message":{"items":[{"title":["Clinical study"],"DOI":"10.1234/study","abstract":"<jats:p>Actual evidence</jats:p>"}]}}),
                "https://doi.org/10.1234/study",
            ),
            (
                "europepmc",
                json!({"resultList":{"result":[{"title":"Clinical trial","source":"MED","id":"1234","abstractText":"Trial evidence"}]}}),
                "https://europepmc.org/article/MED/1234",
            ),
            (
                "wikipedia",
                json!({"query":{"pages":[{"title":"Historia","fullurl":"https://es.wikipedia.org/wiki/Historia","extract":"History of things."}]}}),
                "https://es.wikipedia.org/wiki/Historia",
            ),
            (
                "openlibrary",
                json!({"docs":[{"title":"A book","key":"/works/OL123W","author_name":["An Author"],"first_publish_year":2001}]}),
                "https://openlibrary.org/works/OL123W",
            ),
            (
                "hackernews",
                json!({"hits":[{"title":"An article","objectID":"123","url":"https://example.org/story","story_text":"Story text"}]}),
                "https://example.org/story",
            ),
            (
                "stackexchange",
                json!({"items":[{"title":"Rust question","link":"https://stackoverflow.com/questions/123/example","tags":["rust"],"score":2}]}),
                "https://stackoverflow.com/questions/123/example",
            ),
            (
                "internetarchive",
                json!({"response":{"docs":[{"identifier":"a-book","title":"A book","description":"Book description"}]}}),
                "https://archive.org/details/a-book",
            ),
            (
                "datacite",
                json!({"data":[{"id":"10.1234/dataset","attributes":{"titles":[{"title":"Climate data"}],"descriptions":[{"description":"Measured data"}],"publicationYear":2024}}]}),
                "https://doi.org/10.1234/dataset",
            ),
        ];
        for (name, payload, url) in fixtures {
            let rows = normalize(name, &payload).unwrap();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0]["source"], name);
            assert_eq!(rows[0]["url"], url);
            assert!(!rows[0]["snippet"].as_str().unwrap().contains('<'));
        }
        assert!(normalize(
            "hackernews",
            &json!({"hits":[{"title":"bad","url":"javascript:alert(1)"}]})
        )
        .unwrap()
        .is_empty());
    }
}
