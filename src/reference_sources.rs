//! Package registries, reference collections, and public institutional catalogs.
use super::{clean, endpoint, text, url_with_path, Request};
use reqwest::Method;
use serde_json::{json, Value};
use url::Url;

pub const NAMES: &[&str] = &[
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
fn is_wiki(name: &str) -> bool {
    matches!(
        name,
        "wikisource" | "wikibooks" | "wikivoyage" | "wikiquote"
    )
}

/// npm rejects search text longer than 64 characters with HTTP 400.
const NPM_QUERY_CHARS: usize = 64;
fn bounded_query(name: &str, query: &str) -> String {
    if name != "npm" || query.chars().count() <= NPM_QUERY_CHARS {
        return query.to_owned();
    }
    let mut out = String::new();
    for word in query.split_whitespace() {
        let next = if out.is_empty() { word.chars().count() } else { out.chars().count() + 1 + word.chars().count() };
        if next > NPM_QUERY_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        query.chars().take(NPM_QUERY_CHARS).collect()
    } else {
        out
    }
}

pub fn build(
    name: &str,
    cfg: &Value,
    query: &str,
    count: &str,
    opts: &Value,
) -> Result<Request, String> {
    let lang = opts["lang"]
        .as_str()
        .unwrap_or("en")
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    if is_wiki(name)
        && (!(2..=12).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase()))
    {
        return Err("invalid Wikimedia language".into());
    }
    let wiki = format!("https://{lang}.{name}.org");
    let (base, path, key, cap) = match name {
        "npm" => ("https://registry.npmjs.org", "/-/v1/search", "text", "size"),
        "crates" => ("https://crates.io", "/api/v1/crates", "q", "per_page"),
        "nuget" => ("https://azuresearch-usnc.nuget.org", "/query", "q", "take"),
        "worldbankdocs" => (
            "https://search.worldbank.org",
            "/api/v3/wds",
            "qterm",
            "rows",
        ),
        "nasa" => ("https://images-api.nasa.gov", "/search", "q", "page_size"),
        n if is_wiki(n) => (wiki.as_str(), "/w/api.php", "gsrsearch", "gsrlimit"),
        _ => return Err("unknown reference source".into()),
    };
    let mut url =
        Url::parse(&endpoint(cfg, base, path)).map_err(|_| "invalid reference source URL")?;
    {
        let mut p = url.query_pairs_mut();
        p.append_pair(key, &bounded_query(name, query))
            .append_pair(cap, count);
        match name {
            "nuget" => {
                p.append_pair("prerelease", "false")
                    .append_pair("semVerLevel", "2.0.0");
            }
            "worldbankdocs" => {
                p.append_pair("format", "json")
                    .append_pair("fl", "display_title,url,abstracts,docdt");
            }
            n if is_wiki(n) => {
                p.append_pair("action", "query")
                    .append_pair("generator", "search")
                    .append_pair("prop", "info")
                    .append_pair("inprop", "url")
                    .append_pair("format", "json")
                    .append_pair("formatversion", "2");
            }
            _ => {}
        }
    }
    Ok(Request {
        method: Method::GET,
        url: url.into(),
        headers: vec![
            ("Accept".into(), "application/json".into()),
            (
                "User-Agent".into(),
                "DeepSearch/2.0 (public catalog search)".into(),
            ),
        ],
        body: None,
    })
}

pub fn normalize(name: &str, payload: &Value) -> Result<Vec<Value>, String> {
    if !NAMES.contains(&name) {
        return Err("unknown reference source".into());
    }
    if payload.get("error").is_some()
        || payload.get("errors").is_some()
        || payload.get("reason").is_some()
    {
        return Err(format!("{name}: API error"));
    }
    if is_wiki(name) && payload["batchcomplete"] == true && payload.get("query").is_none() {
        return Ok(vec![]);
    }
    let rows: Vec<&Value> = if name == "worldbankdocs" {
        payload["documents"]
            .as_object()
            .ok_or_else(|| format!("{name}: invalid response"))?
            .iter()
            .filter(|(key, _)| key.as_str() != "facets")
            .map(|(_, row)| row)
            .take(8)
            .collect()
    } else {
        let values = match name {
            "npm" => &payload["objects"],
            "crates" => &payload["crates"],
            "nuget" => &payload["data"],
            "nasa" => &payload["collection"]["items"],
            _ => &payload["query"]["pages"],
        };
        values
            .as_array()
            .ok_or_else(|| format!("{name}: invalid response"))?
            .iter()
            .take(8)
            .collect()
    };
    let mut out = vec![];
    for r in rows.into_iter().filter(|r| r.is_object()) {
        let (title, url, evidence, evidence_url) = match name {
            "npm" => {
                let p = &r["package"];
                let url = text(&p["links"]["npm"]);
                (
                    text(&p["name"]),
                    url.clone(),
                    format!("{} {}", text(&p["description"]), text(&p["version"])),
                    url,
                )
            }
            "crates" => {
                let Some(id) = r["id"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let url = url_with_path("https://crates.io", &format!("/crates/{id}"));
                (
                    text(&r["name"]),
                    url.clone(),
                    format!("{} {}", text(&r["description"]), text(&r["max_version"])),
                    url,
                )
            }
            "nuget" => {
                let Some(id) = r["id"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let url = url_with_path("https://www.nuget.org", &format!("/packages/{id}"));
                (
                    id.to_owned(),
                    url.clone(),
                    format!("{} {}", text(&r["description"]), text(&r["version"])),
                    url,
                )
            }
            "worldbankdocs" => {
                let url = text(&r["url"]);
                (
                    text(&r["display_title"]),
                    url.clone(),
                    format!("{} {}", text(&r["abstracts"]["cdata!"]), text(&r["docdt"])),
                    url,
                )
            }
            "nasa" => {
                let d = &r["data"][0];
                let Some(id) = d["nasa_id"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let url = url_with_path("https://images.nasa.gov", &format!("/details/{id}"));
                // Search by the stable asset ID returns this descriptive catalog metadata.
                let mut metadata = Url::parse("https://images-api.nasa.gov/search").unwrap();
                metadata.query_pairs_mut().append_pair("nasa_id", id);
                (
                    text(&d["title"]),
                    url,
                    text(&d["description"]),
                    metadata.into(),
                )
            }
            _ => (
                text(&r["title"]),
                text(&r["fullurl"]),
                String::new(),
                String::new(),
            ),
        };
        let title = clean(&title, 160);
        if title.is_empty() || !super::super::SiteFilter::default().allows(&url) {
            continue;
        }
        let evidence = clean(&evidence, 4000);
        let mut row =
            json!({"title":title, "url":url, "snippet":clean(&evidence,400), "source":name});
        if name == "nasa" {
            let mut previews = r["links"].as_array().into_iter().flatten()
                .filter(|link| (link["rel"] == "preview" || link["rel"] == "alternate") && link["render"] == "image")
                .take(24)
                .map(|link| json!({"kind":"image","url":link["href"],"title":title,"caption":clean(&evidence,1500)}))
                .collect::<Vec<_>>();
            // Catalog URLs identify observed video/audio items; asset binaries are not fetched.
            if let Some(kind @ ("video" | "audio")) = r["data"][0]["media_type"].as_str() {
                let thumbnail = crate::extraction::normalize_media(&previews, &url, "")
                    .first()
                    .map(|m| m["url"].clone());
                previews = vec![
                    json!({"kind":kind,"url":url,"title":title,"caption":clean(&evidence,1500),"thumbnail_url":thumbnail}),
                ];
            }
            row["media"] = json!(crate::extraction::normalize_media(&previews, &url, ""));
        }
        if !evidence.is_empty() && super::super::SiteFilter::default().allows(&evidence_url) {
            row["evidence_text"] = json!(evidence);
            row["evidence_kind"] = json!("catalog_metadata");
            row["evidence_url"] = json!(evidence_url);
        }
        out.push(row);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nasa_media_uses_only_observed_preview_links() {
        let payload = json!({"collection":{"items":[{"data":[{"nasa_id":"Apollo 11","title":"Moon","description":"Lunar landing","media_type":"video"}],"links":[{"rel":"preview","render":"image","href":"https://images-assets.nasa.gov/video/Apollo/preview.jpg"},{"rel":"alternate","href":"https://images-assets.nasa.gov/collection.json"}]}]}});
        let rows = normalize("nasa", &payload).unwrap();
        assert_eq!(rows[0]["media"].as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["media"][0]["kind"], "video");
        assert_eq!(
            rows[0]["media"][0]["url"],
            "https://images.nasa.gov/details/Apollo%2011"
        );
        assert_eq!(
            rows[0]["media"][0]["thumbnail_url"],
            "https://images-assets.nasa.gov/video/Apollo/preview.jpg"
        );
        assert_eq!(
            rows[0]["media"][0]["source_url"],
            "https://images.nasa.gov/details/Apollo%2011"
        );
        let payload = json!({"collection":{"items":[{"data":[{"nasa_id":"Mission audio","title":"Mission audio","media_type":"audio"}]}]}});
        let rows = normalize("nasa", &payload).unwrap();
        assert_eq!(rows[0]["media"][0]["kind"], "audio");
        assert_eq!(
            rows[0]["media"][0]["url"],
            "https://images.nasa.gov/details/Mission%20audio"
        );
        assert!(rows[0]["media"][0].get("thumbnail_url").is_none());
    }
    #[test]
    fn npm_query_fits_registry_limit_at_a_word_boundary() {
        let long = "tributo rock bares foros Ciudad de México programación conciertos agenda";
        let r = build("npm", &json!({}), long, "3", &json!({})).unwrap();
        let u = Url::parse(&r.url).unwrap();
        let text = u.query_pairs().find(|(k, _)| k == "text").unwrap().1;
        assert!(text.chars().count() <= 64);
        assert!(long.starts_with(text.as_ref()));
        assert!(!text.ends_with(' '));
        let word = "a".repeat(80);
        let r = build("npm", &json!({}), &word, "3", &json!({})).unwrap();
        let u = Url::parse(&r.url).unwrap();
        assert_eq!(u.query_pairs().find(|(k, _)| k == "text").unwrap().1.chars().count(), 64);
    }
    #[test]
    fn reference_requests_encode_queries_and_counts_without_credentials() {
        for (name, host, key, cap) in [
            ("npm", "registry.npmjs.org", "text", "size"),
            ("crates", "crates.io", "q", "per_page"),
            ("nuget", "azuresearch-usnc.nuget.org", "q", "take"),
            ("worldbankdocs", "search.worldbank.org", "qterm", "rows"),
            ("nasa", "images-api.nasa.gov", "q", "page_size"),
            ("wikisource", "es.wikisource.org", "gsrsearch", "gsrlimit"),
            ("wikibooks", "es.wikibooks.org", "gsrsearch", "gsrlimit"),
            ("wikivoyage", "es.wikivoyage.org", "gsrsearch", "gsrlimit"),
            ("wikiquote", "es.wikiquote.org", "gsrsearch", "gsrlimit"),
        ] {
            let r = build(
                name,
                &json!({}),
                "clima & océano",
                "3",
                &json!({"lang":"es-MX"}),
            )
            .unwrap();
            let u = Url::parse(&r.url).unwrap();
            assert_eq!(u.host_str(), Some(host));
            assert!(u
                .query_pairs()
                .any(|(k, v)| k == key && v == "clima & océano"));
            assert!(u.query_pairs().any(|(k, v)| k == cap && v == "3"));
            assert_eq!(r.method, Method::GET);
            assert!(r.headers.iter().all(|(k, _)| k != "Authorization"));
        }
        assert!(build(
            "wikibooks",
            &json!({}),
            "x",
            "3",
            &json!({"lang":"evil.example/path"})
        )
        .is_err());
        assert!(build("unknown", &json!({}), "x", "3", &json!({})).is_err());
    }
    #[test]
    fn package_and_institution_metadata_has_honest_provenance() {
        let cases = [
            (
                "npm",
                json!({"objects":[{"package":{"name":"@scope/pkg","version":"1.0","description":"<b>package description</b>","links":{"npm":"https://www.npmjs.com/package/@scope/pkg"}}}]}),
                "https://www.npmjs.com/package/@scope/pkg",
            ),
            (
                "crates",
                json!({"crates":[{"id":"serde","name":"serde","max_version":"1.0","description":"Serialization"}]}),
                "https://crates.io/crates/serde",
            ),
            (
                "nuget",
                json!({"data":[{"id":"Newtonsoft.Json","description":"JSON framework","version":"13","registration":"https://api.nuget.org/v3/registration5-semver1/newtonsoft.json/index.json"}]}),
                "https://www.nuget.org/packages/Newtonsoft.Json",
            ),
            (
                "worldbankdocs",
                json!({"documents":{"facets":{},"D123":{"display_title":"Climate report","url":"https://documents.worldbank.org/curated/en/123","abstracts":{"cdata!":"<p>Climate evidence</p>"},"docdt":"2020"}}}),
                "https://documents.worldbank.org/curated/en/123",
            ),
            (
                "nasa",
                json!({"collection":{"items":[{"data":[{"nasa_id":"Apollo 11","title":"<b>Moon</b>","description":"Moon landing"}]}]}}),
                "https://images.nasa.gov/details/Apollo%2011",
            ),
        ];
        for (name, payload, expected_url) in cases {
            let rows = normalize(name, &payload).unwrap();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0]["url"], expected_url);
            assert_eq!(rows[0]["source"], name);
            assert_eq!(rows[0]["evidence_kind"], "catalog_metadata");
            assert!(!rows[0]["evidence_text"].as_str().unwrap().contains('<'));
            assert!(rows[0]["evidence_url"]
                .as_str()
                .unwrap()
                .starts_with("https://"));
        }
    }
    #[test]
    fn wikimedia_search_metadata_does_not_masquerade_as_read_content() {
        for name in ["wikisource", "wikibooks", "wikivoyage", "wikiquote"] {
            let p = json!({"query":{"pages":[{"title":"<b>Mexico</b>","fullurl":format!("https://en.{name}.org/wiki/Mexico")} ]}});
            let rows = normalize(name, &p).unwrap();
            assert_eq!(rows[0]["title"], "Mexico");
            assert!(rows[0].get("evidence_text").is_none());
            assert!(normalize(name, &json!({"batchcomplete":true}))
                .unwrap()
                .is_empty());
        }
    }
    #[test]
    fn malformed_empty_and_unsafe_reference_payloads_are_distinguished() {
        for (name, key) in [("npm", "objects"), ("crates", "crates"), ("nuget", "data")] {
            assert!(normalize(name, &json!({key:[]})).unwrap().is_empty());
            assert!(normalize(name, &json!({})).is_err());
            assert!(normalize(name, &json!({key:[],"error":"bad request"})).is_err());
        }
        assert!(normalize("worldbankdocs", &json!({"documents":{}}))
            .unwrap()
            .is_empty());
        assert!(normalize("nasa", &json!({"collection":{"items":[]}}))
            .unwrap()
            .is_empty());
        let rows = normalize(
            "npm",
            &json!({"objects":[{"package":{"name":"bad","links":{"npm":"javascript:alert(1)"}}}]}),
        )
        .unwrap();
        assert!(rows.is_empty());
        let row = json!({"id":"serde","name":"<b>serde</b>","description":"a".repeat(9000)});
        let rows = normalize("crates", &json!({"crates":vec![row;20]})).unwrap();
        assert_eq!(rows.len(), 8);
        assert!(rows[0]["evidence_text"].as_str().unwrap().chars().count() <= 4000);
        assert!(
            normalize("crates", &json!({"crates":[{"name":"missing id"}]}))
                .unwrap()
                .is_empty()
        );
    }
}
