//! Public scholarly catalogs, requested only for relevant research topics.
use super::{clean, endpoint, text, url_with_path, Request};
use reqwest::Method;
use serde_json::{json, Value};
use url::Url;

pub const NAMES: &[&str] = &[
    "hal",
    "zenodo",
    "inspirehep",
    "plos",
    "clinicaltrials",
    "doaj",
    "openaire",
];

pub fn build(
    name: &str,
    cfg: &Value,
    query: &str,
    count: &str,
    _opts: &Value,
) -> Result<Request, String> {
    let (base, path) = match name {
        "hal" => ("https://api.archives-ouvertes.fr", "/search/"),
        "zenodo" => ("https://zenodo.org", "/api/records"),
        "inspirehep" => ("https://inspirehep.net", "/api/literature"),
        "plos" => ("https://api.plos.org", "/search"),
        "clinicaltrials" => ("https://clinicaltrials.gov", "/api/v2/studies"),
        "doaj" => ("https://doaj.org", "/api/search/articles"),
        "openaire" => ("https://api.openaire.eu", "/graph/v3/research-products"),
        _ => return Err("unknown scholarly source".into()),
    };
    let mut url =
        Url::parse(&endpoint(cfg, base, path)).map_err(|_| "invalid scholarly source URL")?;
    if name == "doaj" {
        url.path_segments_mut()
            .map_err(|_| "invalid scholarly source URL")?
            .push(query);
    }
    {
        let mut p = url.query_pairs_mut();
        match name {
            "hal" | "plos" => {
                p.append_pair("q", &solr_literal(query))
                    .append_pair("rows", count)
                    .append_pair("wt", "json")
                    .append_pair(
                        "fl",
                        if name == "hal" {
                            "title_s,uri_s,abstract_s"
                        } else {
                            "id,title,abstract"
                        },
                    );
                if name == "plos" {
                    p.append_pair("fq", "doc_type:full");
                }
            }
            "zenodo" => {
                p.append_pair("q", query)
                    .append_pair("size", count)
                    .append_pair("sort", "bestmatch");
            }
            "inspirehep" => {
                p.append_pair("q", query)
                    .append_pair("size", count)
                    .append_pair("fields", "titles,abstracts");
            }
            "clinicaltrials" => {
                p.append_pair("query.term", query)
                    .append_pair("pageSize", count)
                    .append_pair("format", "json")
                    .append_pair(
                        "fields",
                        "NCTId,BriefTitle,BriefSummary,OverallStatus,Condition",
                    );
            }
            "doaj" => {
                p.append_pair("pageSize", count);
            }
            "openaire" => {
                p.append_pair("search", query)
                    .append_pair("pageSize", count);
            }
            _ => unreachable!(),
        }
    }
    Ok(Request {
        method: Method::GET,
        url: url.into(),
        headers: vec![("Accept".into(), "application/json".into())],
        body: None,
    })
}

// These endpoints accept Solr syntax. Ordinary user punctuation is literal,
// so e.g. a DOI or "C++" cannot accidentally become a field/query operator.
fn solr_literal(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for c in query.chars() {
        if "+-!(){}[]^\"~*?:\\&|/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn numeric_id(value: &Value) -> Option<String> {
    let s = text(value);
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then_some(s)
}

pub fn normalize(name: &str, payload: &Value) -> Result<Vec<Value>, String> {
    if payload.get("error").is_some()
        || payload.get("errors").is_some()
        || payload["status"]
            .as_u64()
            .is_some_and(|status| status >= 400)
    {
        return Err(format!("{name}: API error"));
    }
    let rows = match name {
        "hal" | "plos" => &payload["response"]["docs"],
        "zenodo" | "inspirehep" => &payload["hits"]["hits"],
        "clinicaltrials" => &payload["studies"],
        "doaj" | "openaire" => &payload["results"],
        _ => return Err("unknown scholarly source".into()),
    }
    .as_array()
    .ok_or_else(|| format!("{name}: invalid response"))?;
    let mut out = vec![];
    for r in rows.iter().take(8).filter(|r| r.is_object()) {
        let (title, url, evidence, kind) = match name {
            "hal" => (
                text(&r["title_s"]),
                text(&r["uri_s"]),
                text(&r["abstract_s"]),
                "abstract",
            ),
            "zenodo" => (
                text(&r["metadata"]["title"]),
                numeric_id(&r["id"])
                    .map(|id| url_with_path("https://zenodo.org", &format!("/records/{id}")))
                    .unwrap_or_default(),
                text(&r["metadata"]["description"]),
                "catalog_metadata",
            ),
            "inspirehep" => (
                text(&r["metadata"]["titles"][0]["title"]),
                numeric_id(&r["id"])
                    .map(|id| url_with_path("https://inspirehep.net", &format!("/literature/{id}")))
                    .unwrap_or_default(),
                text(&r["metadata"]["abstracts"][0]["value"]),
                "abstract",
            ),
            "plos" => (
                text(&r["title"]),
                r["id"]
                    .as_str()
                    .filter(|s| s.starts_with("10."))
                    .map(|doi| url_with_path("https://doi.org", doi))
                    .unwrap_or_default(),
                text(&r["abstract"]),
                "abstract",
            ),
            "clinicaltrials" => {
                let protocol = &r["protocolSection"];
                let identification = &protocol["identificationModule"];
                let url = identification["nctId"]
                    .as_str()
                    .filter(|id| {
                        id.len() == 11
                            && id.starts_with("NCT")
                            && id[3..].bytes().all(|b| b.is_ascii_digit())
                    })
                    .map(|id| url_with_path("https://clinicaltrials.gov", &format!("/study/{id}")))
                    .unwrap_or_default();
                let summary = text(&protocol["descriptionModule"]["briefSummary"]);
                let status = text(&protocol["statusModule"]["overallStatus"]);
                let evidence = if status.is_empty() {
                    summary
                } else {
                    format!("Registered study status: {status}. {summary}")
                };
                (
                    text(&identification["briefTitle"]),
                    url,
                    evidence,
                    "catalog_metadata",
                )
            }
            "doaj" => (
                text(&r["bibjson"]["title"]),
                r["id"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                    .map(|id| url_with_path("https://doaj.org", &format!("/article/{id}")))
                    .unwrap_or_default(),
                text(&r["bibjson"]["abstract"]),
                "abstract",
            ),
            "openaire" => {
                let doi = r["pids"].as_array().and_then(|pids| {
                    pids.iter().find(|p| {
                        p["scheme"] == "doi"
                            && p["value"].as_str().is_some_and(|v| v.starts_with("10."))
                    })
                });
                let url = if let Some(doi) = doi {
                    url_with_path("https://doi.org", &text(&doi["value"]))
                } else if let Some(id) = r["id"].as_str().filter(|s| !s.is_empty()) {
                    let mut u =
                        Url::parse("https://api.openaire.eu/graph/v3/research-products").unwrap();
                    u.path_segments_mut().unwrap().push(id);
                    u.into()
                } else {
                    String::new()
                };
                (
                    text(&r["mainTitle"]),
                    url,
                    text(&r["descriptions"]),
                    "catalog_metadata",
                )
            }
            _ => unreachable!(),
        };
        let title = clean(&title, 160);
        if title.is_empty() || !super::super::SiteFilter::default().allows(&url) {
            continue;
        }
        let evidence = clean(&evidence, 4000);
        let mut row = json!({"title":title,"url":url,"snippet":super::super::trim(&evidence,400),"source":name});
        if !evidence.is_empty() {
            row["evidence_text"] = json!(evidence);
            row["evidence_kind"] = json!(kind);
            row["evidence_url"] = row["url"].clone();
        }
        out.push(row);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> Vec<(&'static str, Value, &'static str)> {
        vec![
            (
                "openaire",
                json!({"results":[{"id":"doi::abc","mainTitle":"Climate","descriptions":["<p>Evidence &amp; data</p>"],"pids":[{"scheme":"doi","value":"10.1234/climate"}]}]}),
                "https://doi.org/10.1234/climate",
            ),
            (
                "hal",
                json!({"response":{"docs":[{"title_s":["<b>Climate</b>"],"uri_s":"https://hal.science/hal-123v1","abstract_s":["<p>Evidence &amp; data</p>"]}]}}),
                "https://hal.science/hal-123v1",
            ),
            (
                "zenodo",
                json!({"hits":{"hits":[{"id":123,"metadata":{"title":"Climate","description":"<p>Evidence &amp; data</p>"}}]}}),
                "https://zenodo.org/records/123",
            ),
            (
                "inspirehep",
                json!({"hits":{"hits":[{"id":"123","metadata":{"titles":[{"title":"Climate"}],"abstracts":[{"value":"<p>Evidence &amp; data</p>"}]}}]}}),
                "https://inspirehep.net/literature/123",
            ),
            (
                "plos",
                json!({"response":{"docs":[{"id":"10.1371/journal.pone.123","title":"Climate","abstract":["<p>Evidence &amp; data</p>"]}]}}),
                "https://doi.org/10.1371/journal.pone.123",
            ),
            (
                "clinicaltrials",
                json!({"studies":[{"protocolSection":{"identificationModule":{"nctId":"NCT01234567","briefTitle":"Climate"},"descriptionModule":{"briefSummary":"<p>Evidence &amp; data</p>"},"statusModule":{"overallStatus":"RECRUITING"}}}]}),
                "https://clinicaltrials.gov/study/NCT01234567",
            ),
            (
                "doaj",
                json!({"results":[{"id":"abc123","bibjson":{"title":"Climate","abstract":"<p>Evidence &amp; data</p>"}}]}),
                "https://doaj.org/article/abc123",
            ),
        ]
    }

    #[test]
    fn scholarly_fixture_normalization_preserves_evidence_provenance() {
        for (name, payload, expected_url) in fixtures() {
            let rows = normalize(name, &payload).unwrap();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0]["title"], "Climate", "{name}");
            assert_eq!(rows[0]["url"], expected_url, "{name}");
            assert_eq!(rows[0]["evidence_url"], expected_url, "{name}");
            assert!(
                rows[0]["evidence_text"]
                    .as_str()
                    .unwrap()
                    .contains("Evidence & data"),
                "{name}"
            );
            assert_eq!(rows[0]["source"], name);
            assert_eq!(
                rows[0]["evidence_kind"],
                if matches!(name, "clinicaltrials" | "zenodo" | "openaire") {
                    "catalog_metadata"
                } else {
                    "abstract"
                }
            );
        }
    }

    #[test]
    fn scholarly_request_parameters_encode_arbitrary_query_and_obey_count() {
        for name in NAMES {
            let r = build(name, &json!({}), "climate & salud / test", "3", &json!({})).unwrap();
            let u = Url::parse(&r.url).unwrap();
            assert_eq!(u.scheme(), "https");
            let count_key = match *name {
                "hal" | "plos" => "rows",
                "zenodo" | "inspirehep" => "size",
                _ => "pageSize",
            };
            assert!(
                u.query_pairs().any(|(k, v)| k == count_key && v == "3"),
                "{name}"
            );
            assert!(r.body.is_none());
            assert!(!r
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
            if *name == "doaj" {
                assert_eq!(u.path_segments().unwrap().count(), 4);
                assert!(u.path().contains("%2F"));
            } else {
                assert!(u
                    .query_pairs()
                    .any(|(_, v)| v.contains("climate") && v.contains("salud")));
            }
        }
    }

    #[test]
    fn scholarly_empty_errors_malformed_and_caps_are_distinct() {
        for (name, mut payload, _) in fixtures() {
            assert!(normalize(name, &json!({"error":"denied"})).is_err());
            assert!(normalize(name, &json!({})).is_err());
            let rows = match name {
                "hal" | "plos" => &mut payload["response"]["docs"],
                "zenodo" | "inspirehep" => &mut payload["hits"]["hits"],
                "clinicaltrials" => &mut payload["studies"],
                _ => &mut payload["results"],
            };
            let original = rows[0].clone();
            *rows = json!(vec![original; 12]);
            assert_eq!(normalize(name, &payload).unwrap().len(), 8);
            let empty = match name {
                "hal" | "plos" => json!({"response":{"docs":[]}}),
                "zenodo" | "inspirehep" => json!({"hits":{"hits":[]}}),
                "clinicaltrials" => json!({"studies":[]}),
                _ => json!({"results":[]}),
            };
            assert!(normalize(name, &empty).unwrap().is_empty());
        }
        assert!(normalize(
            "hal",
            &json!({"response":{"docs":[{"title_s":["Title"],"uri_s":"javascript:alert(1)"}]}})
        )
        .unwrap()
        .is_empty());
        assert!(normalize(
            "inspirehep",
            &json!({"hits":{"hits":[{"id":"../admin","metadata":{"titles":[{"title":"Title"}]}}]}})
        )
        .unwrap()
        .is_empty());
        assert!(normalize("clinicaltrials", &json!({"studies":[{"protocolSection":{"identificationModule":{"nctId":"garbage","briefTitle":"Title"}}}]})).unwrap().is_empty());
        let rows = normalize("hal", &json!({"response":{"docs":[{"title_s":["Title"],"uri_s":"https://hal.science/1","abstract_s":["ñ".repeat(10000)]}]}})).unwrap();
        assert!(rows[0]["evidence_text"].as_str().unwrap().chars().count() <= 4000);
        assert!(normalize("unknown", &json!({})).is_err());
    }

    #[test]
    fn scholarly_missing_abstracts_and_openaire_missing_doi_remain_citable() {
        let rows = normalize(
            "openaire",
            &json!({"results":[{"id":"repo::abc","mainTitle":"Record"}]}),
        )
        .unwrap();
        assert_eq!(
            rows[0]["url"],
            "https://api.openaire.eu/graph/v3/research-products/repo::abc"
        );
        assert!(rows[0].get("evidence_text").is_none());
    }

    /// Set an absolute directory containing NAME.json responses captured from
    /// the public APIs. Kept opt-in because network availability is not a unit
    /// test condition and the snapshots are not committed research content.
    #[test]
    #[ignore = "requires fresh API payloads in DEEPSEARCH_SCHOLARLY_FIXTURES"]
    fn scholarly_captured_live_payloads_normalize() {
        let root = std::env::var("DEEPSEARCH_SCHOLARLY_FIXTURES").unwrap();
        assert!(std::path::Path::new(&root).is_absolute());
        for name in NAMES {
            let payload: Value = serde_json::from_slice(
                &std::fs::read(std::path::Path::new(&root).join(format!("{name}.json"))).unwrap(),
            )
            .unwrap();
            let rows = normalize(name, &payload).unwrap();
            assert_eq!(rows.len(), 2, "{name}: expected two real captured records");
            for row in &rows {
                assert!(!row["title"].as_str().unwrap().is_empty());
                assert!(
                    super::super::super::SiteFilter::default().allows(row["url"].as_str().unwrap())
                );
                if let Some(evidence) = row["evidence_text"].as_str() {
                    assert!(evidence.chars().count() <= 4000);
                    assert_eq!(row["evidence_url"], row["url"]);
                }
            }
            println!("{name}: {} normalized live records", rows.len());
        }
    }
}
