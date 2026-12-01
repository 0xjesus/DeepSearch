#[path = "reference_sources.rs"]
mod reference;
#[path = "scholarly_sources.rs"]
mod scholarly;
// Bounded, no-key catalogs supplement web results; none is a general web index.
use super::{endpoint, site_operators, trim, Request};
use reqwest::Method;
use serde_json::{json, Value};
use url::Url;

pub const NAMES: [&str; 24] = [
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

#[cfg(test)]
pub fn select(query: &str, opts: &Value) -> Vec<&'static str> {
    select_enabled(query, opts, |_| true)
}

fn bounded_sources(
    names: Vec<&'static str>,
    query: &str,
    enabled: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    let mut seen = std::collections::HashSet::new();
    let mut names: Vec<_> = names
        .into_iter()
        .filter(|n| enabled(n) && seen.insert(*n))
        .collect();
    // Keep two topic anchors; vary the remaining sources across query wording.
    if names.len() > 6 {
        let hash = query
            .to_lowercase()
            .bytes()
            .fold(14695981039346656037u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(1099511628211)
            });
        let length = names.len() - 2;
        names[2..].rotate_left(hash as usize % length);
        names.truncate(6);
    }
    names
}

/// Lexical topic routing, not a relevance guarantee. Filter disabled sources before the cap.
pub fn select_enabled(
    query: &str,
    opts: &Value,
    enabled: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    if opts["mode"] != "deep" || !opts["freshness"].is_null() {
        return vec![];
    }
    let q = query.to_lowercase();
    let has = |words: &[&str]| {
        words.iter().any(|word| {
            if word.contains([' ', '.', '#']) {
                q.contains(word)
            } else {
                q.split(|c: char| !c.is_alphanumeric())
                    .any(|token| token.starts_with(word))
            }
        })
    };
    let mut names = vec![];
    // Explicit source requests precede inferred topics, while domain filters still apply later.
    for name in NAMES {
        if q.split(|c: char| !c.is_alphanumeric())
            .any(|token| token == name)
        {
            names.push(name);
        }
    }
    if has(&["world bank", "banco mundial"]) {
        names.push("worldbankdocs");
    }
    if has(&[
        "medic",
        "clinical",
        "clínic",
        "health",
        "salud",
        "disease",
        "enfermed",
        "hair",
        "cabello",
        "alopecia",
        "cancer",
        "cáncer",
        "treatment",
        "tratamiento",
        "pubmed",
        "minoxidil",
        "finasterid",
        "dermatolog",
        "trial",
        "ensayo",
        "placebo",
    ]) {
        names.extend([
            "europepmc",
            "crossref",
            "clinicaltrials",
            "plos",
            "doaj",
            "hal",
            "openaire",
        ]);
    }
    if has(&[
        "software",
        "program",
        "rust",
        "python",
        "javascript",
        "typescript",
        "github",
        "stackover",
        "database",
        "api",
        "linux",
        "startup",
        "node",
        "dotnet",
        "java",
        ".net",
        "c#",
    ]) {
        names.extend(["stackexchange", "hackernews", "wikibooks"]);
    }
    if has(&["rust", "cargo", "crate"]) {
        names.insert(0, "crates");
    }
    if has(&[
        "npm",
        "javascript",
        "typescript",
        "node.js",
        "nodejs",
        "frontend",
    ]) || q
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| token == "react")
    {
        names.insert(0, "npm");
    }
    if has(&["nuget", "dotnet", ".net", "csharp", "c#"]) {
        names.insert(0, "nuget");
    }
    if has(&[
        "dataset",
        "datos",
        "climate",
        "clima",
        "data set",
        "statistics",
        "estadíst",
    ]) {
        names.extend([
            "datacite",
            "zenodo",
            "worldbankdocs",
            "crossref",
            "hal",
            "openaire",
        ]);
    }
    if has(&[
        // Product-price adjectives such as "económica" or "economical" are not
        // economics topics. Use subject nouns and policy/growth phrases instead.
        "economía",
        "economia",
        "economy",
        "economies",
        "economics",
        "macroeconom",
        "microeconom",
        "econometr",
        "economic growth",
        "economic policy",
        "economic outlook",
        "economic development",
        "crecimiento económ",
        "crecimiento econom",
        "política económ",
        "politica econom",
        "poverty",
        "pobreza",
        "development",
        "desarrollo",
        "world bank",
        "banco mundial",
    ]) {
        names.extend(["worldbankdocs", "datacite", "openaire", "hal"]);
    }
    if has(&[
        "book",
        "libro",
        "history",
        "historia",
        "archive",
        "archivo",
        "literatur",
        "bibliograf",
        "primary source",
        "fuente primaria",
        "public domain",
        "dominio público",
    ]) {
        names.extend([
            "openlibrary",
            "internetarchive",
            "wikisource",
            "wikibooks",
            "doaj",
        ]);
    }
    if has(&["quote", "quotation", "frase", "cita textual"]) {
        names.extend(["wikiquote", "wikisource", "internetarchive"]);
    }
    if has(&[
        "travel", "tourism", "viaje", "turismo", "destino", "itinerar",
    ]) {
        names.extend(["wikivoyage", "worldbankdocs"]);
    }
    if has(&["manual", "tutorial", "textbook", "libro de texto"]) {
        names.push("wikibooks");
    }
    if has(&[
        "physics",
        "física",
        "quantum",
        "cuántic",
        "cosmolog",
        "particle",
        "partícul",
        "higgs",
        "astronom",
        "dark matter",
        "materia oscura",
        "black hole",
        "agujero negro",
        "neutrino",
        "relativ",
    ]) {
        names.extend(["inspirehep", "hal", "zenodo", "crossref", "openaire"]);
    }
    if has(&[
        "nasa",
        "apollo",
        "artemis",
        "space",
        "espacio",
        "astronom",
        "lunar",
        "telescope",
        "telescopio",
    ]) {
        names.extend(["nasa", "inspirehep"]);
    }
    if has(&[
        "study",
        "studies",
        "estudio",
        "research",
        "investig",
        "evidence",
        "evidencia",
        "paper",
        "science",
        "cien",
        "doi.org",
        "biology",
        "biolog",
        "genom",
        "ecolog",
    ]) {
        names.extend(["crossref", "hal", "doaj", "openaire", "zenodo", "plos"]);
    }
    names.push("wikipedia");
    bounded_sources(names, query, enabled)
}

pub fn build(
    name: &str,
    cfg: &Value,
    query: &str,
    limit: usize,
    opts: &Value,
) -> Result<Request, String> {
    if !cfg.is_object() || cfg["enabled"] == false {
        return Err(format!("{name} sin configurar o desactivado"));
    }
    if opts["mode"] == "news" || !opts["freshness"].is_null() {
        return Err(format!("{name}: temporal filtering is not supported"));
    }
    let stripped = site_operators().replace_all(query, " ");
    let query = stripped
        .split_whitespace()
        .filter(|s| !matches!(*s, "OR" | "AND"))
        .collect::<Vec<_>>()
        .join(" ");
    if query.is_empty() {
        return Err("empty catalog query".into());
    }
    let count = limit.clamp(1, 8).to_string();
    if scholarly::NAMES.contains(&name) {
        return scholarly::build(name, cfg, &query, &count, opts);
    }
    if reference::NAMES.contains(&name) {
        return reference::build(name, cfg, &query, &count, opts);
    }
    let lang = opts["lang"]
        .as_str()
        .unwrap_or("en")
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    if name == "wikipedia"
        && (!(2..=12).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase()))
    {
        return Err("invalid Wikipedia language".into());
    }
    let wiki = format!("https://{lang}.wikipedia.org");
    let (base, path) = match name {
        "crossref" => ("https://api.crossref.org", "/works"),
        "europepmc" => (
            "https://www.ebi.ac.uk",
            "/europepmc/webservices/rest/search",
        ),
        "wikipedia" => (wiki.as_str(), "/w/api.php"),
        "openlibrary" => ("https://openlibrary.org", "/search.json"),
        "hackernews" => ("https://hn.algolia.com", "/api/v1/search"),
        "stackexchange" => ("https://api.stackexchange.com", "/2.3/search/advanced"),
        "internetarchive" => ("https://archive.org", "/advancedsearch.php"),
        "datacite" => ("https://api.datacite.org", "/dois"),
        _ => return Err("unknown public source".into()),
    };
    let mut url =
        Url::parse(&endpoint(cfg, base, path)).map_err(|_| "invalid public source URL")?;
    {
        let mut p = url.query_pairs_mut();
        match name {
            "crossref" => {
                p.append_pair("query", &query).append_pair("rows", &count);
            }
            "europepmc" => {
                p.append_pair("query", &query)
                    .append_pair("format", "json")
                    .append_pair("pageSize", &count)
                    .append_pair("resultType", "core");
            }
            "wikipedia" => {
                p.append_pair("action", "query")
                    .append_pair("generator", "search")
                    .append_pair("gsrsearch", &query)
                    .append_pair("gsrlimit", &count)
                    .append_pair("prop", "info|extracts")
                    .append_pair("inprop", "url")
                    .append_pair("exintro", "1")
                    .append_pair("explaintext", "1")
                    .append_pair("exchars", "1200")
                    .append_pair("format", "json")
                    .append_pair("formatversion", "2");
            }
            "openlibrary" => {
                p.append_pair("q", &query)
                    .append_pair("limit", &count)
                    .append_pair("fields", "key,title,author_name,first_publish_year");
            }
            "hackernews" => {
                p.append_pair("query", &query)
                    .append_pair("tags", "story")
                    .append_pair("hitsPerPage", &count);
            }
            "stackexchange" => {
                p.append_pair("q", &query)
                    .append_pair("site", "stackoverflow")
                    .append_pair("pagesize", &count)
                    .append_pair("sort", "relevance")
                    .append_pair("order", "desc")
                    .append_pair("filter", "withbody");
            }
            "internetarchive" => {
                p.append_pair("q", &format!("({query}) AND mediatype:texts"))
                    .append_pair("rows", &count)
                    .append_pair("output", "json")
                    .append_pair("fl[]", "identifier")
                    .append_pair("fl[]", "title")
                    .append_pair("fl[]", "description");
            }
            "datacite" => {
                p.append_pair("query", &query)
                    .append_pair("page[size]", &count)
                    .append_pair("sort", "relevance")
                    .append_pair(
                        "fields[dois]",
                        "titles,descriptions,publicationYear,doi,url",
                    );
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

fn text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    if let Some(a) = v.as_array() {
        return a.iter().map(text).collect::<Vec<_>>().join("; ");
    }
    if v.is_number() {
        return v.to_string();
    }
    String::new()
}
fn clean(value: &str, max: usize) -> String {
    let bounded = trim(value, 16000);
    let document = dom_query::Document::from(bounded.as_str());
    trim(
        &document
            .select("body")
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        max,
    )
}
fn url_with_path(base: &str, path: &str) -> String {
    let mut url = Url::parse(base).unwrap();
    url.set_path(path);
    url.into()
}
pub fn normalize(name: &str, payload: &Value) -> Result<Vec<Value>, String> {
    if scholarly::NAMES.contains(&name) {
        return scholarly::normalize(name, payload);
    }
    if reference::NAMES.contains(&name) {
        return reference::normalize(name, payload);
    }

    if payload.get("error").is_some()
        || payload.get("errors").is_some()
        || payload.get("error_id").is_some()
    {
        return Err(format!("{name}: API error"));
    }
    // An empty generator response legitimately omits the query section.
    if name == "wikipedia" && payload["batchcomplete"] == true && payload.get("query").is_none() {
        return Ok(vec![]);
    }
    let rows = match name {
        "crossref" => &payload["message"]["items"],
        "europepmc" => &payload["resultList"]["result"],
        "wikipedia" => &payload["query"]["pages"],
        "openlibrary" => &payload["docs"],
        "hackernews" => &payload["hits"],
        "stackexchange" => &payload["items"],
        "internetarchive" => &payload["response"]["docs"],
        "datacite" => &payload["data"],
        _ => return Err("unknown public source".into()),
    }
    .as_array()
    .ok_or_else(|| format!("{name}: invalid response"))?;
    let mut out = vec![];
    for r in rows.iter().take(8).filter(|r| r.is_object()) {
        let (title, url, evidence, kind) = match name {
            "crossref" => (
                text(&r["title"]),
                if let Some(doi) = r["DOI"].as_str() {
                    url_with_path("https://doi.org", doi)
                } else {
                    text(&r["URL"])
                },
                text(&r["abstract"]),
                "abstract",
            ),
            "europepmc" => (
                text(&r["title"]),
                if r["source"].as_str().is_some() && r["id"].as_str().is_some() {
                    url_with_path(
                        "https://europepmc.org",
                        &format!("/article/{}/{}", text(&r["source"]), text(&r["id"])),
                    )
                } else {
                    String::new()
                },
                text(&r["abstractText"]),
                "abstract",
            ),
            "wikipedia" => (
                text(&r["title"]),
                text(&r["fullurl"]),
                text(&r["extract"]),
                "encyclopedia_intro",
            ),
            "openlibrary" => (
                text(&r["title"]),
                if r["key"].as_str().is_some_and(|s| s.starts_with("/works/")) {
                    url_with_path("https://openlibrary.org", &text(&r["key"]))
                } else {
                    String::new()
                },
                format!(
                    "{} {}",
                    text(&r["author_name"]),
                    text(&r["first_publish_year"])
                ),
                "catalog_metadata",
            ),
            "hackernews" => (
                text(&r["title"]),
                if r["url"].as_str().is_some_and(|u| !u.is_empty()) {
                    text(&r["url"])
                } else if r["objectID"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                {
                    format!(
                        "https://news.ycombinator.com/item?id={}",
                        text(&r["objectID"])
                    )
                } else {
                    String::new()
                },
                text(&r["story_text"]),
                "community_post",
            ),
            "stackexchange" => (
                text(&r["title"]),
                text(&r["link"]),
                text(&r["body"]),
                "community_post",
            ),
            "internetarchive" => (
                text(&r["title"]),
                if let Some(id) = r["identifier"].as_str().filter(|s| !s.is_empty()) {
                    url_with_path("https://archive.org", &format!("/details/{id}"))
                } else {
                    String::new()
                },
                text(&r["description"]),
                "catalog_metadata",
            ),
            "datacite" => {
                let a = &r["attributes"];
                (
                    text(&a["titles"][0]["title"]),
                    if let Some(doi) = r["id"].as_str().filter(|s| s.starts_with("10.")) {
                        url_with_path("https://doi.org", doi)
                    } else {
                        String::new()
                    },
                    text(&a["descriptions"][0]["description"]),
                    "catalog_metadata",
                )
            }
            _ => unreachable!(),
        };
        if title.is_empty() || !super::SiteFilter::default().allows(&url) {
            continue;
        }
        let evidence = clean(&evidence, 4000);
        let mut row = json!({"title":clean(&title, 160),"url":url,"snippet":trim(&evidence, 400),"source":name});
        if !evidence.is_empty() {
            row["evidence_text"] = json!(evidence);
            row["evidence_kind"] = json!(kind);
            row["evidence_url"] = if name == "hackernews" {
                r["objectID"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                    .map(|id| json!(format!("https://news.ycombinator.com/item?id={id}")))
                    .unwrap_or(Value::Null)
            } else {
                row["url"].clone()
            };
        }
        out.push(row);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_selection_uses_remaining_enabled_capacity() {
        let opts = json!({"mode":"deep"});
        let selected = select_enabled("clinical software dataset history study", &opts, |n| {
            n == "wikipedia"
        });
        assert_eq!(selected, vec!["wikipedia"]);
    }

    #[test]
    fn source_selection_rotates_bounded_related_candidates() {
        let pool = vec![
            "europepmc",
            "crossref",
            "hal",
            "zenodo",
            "plos",
            "doaj",
            "clinicaltrials",
            "wikipedia",
        ];
        let first = bounded_sources(pool.clone(), "clinical trial one", |_| true);
        let all: std::collections::HashSet<_> = (0..32)
            .flat_map(|i| bounded_sources(pool.clone(), &format!("clinical trial {i}"), |_| true))
            .collect();
        assert_eq!(first.len(), 6);
        assert_eq!(&first[..2], &["europepmc", "crossref"]);
        assert_eq!(all.len(), pool.len());
        assert_eq!(
            bounded_sources(pool, "q", |n| n == "wikipedia"),
            vec!["wikipedia"]
        );
    }

    #[test]
    fn affordable_products_do_not_trigger_economic_research_catalogs() {
        let deep = json!({"mode":"deep"});
        for query in [
            "lavadora frontal económica México Midea Hisense opiniones",
            "guitarra eléctrica económica cómoda opiniones",
            "economical washing machine reviews",
        ] {
            let sources = select(query, &deep);
            assert!(
                !sources
                    .iter()
                    .any(|name| matches!(*name, "worldbankdocs" | "datacite" | "openaire" | "hal")),
                "{query}: {sources:?}"
            );
        }
        for query in [
            "economía de México",
            "política económica de México",
            "global economic growth",
            "economics poverty development",
        ] {
            assert!(select(query, &deep).contains(&"worldbankdocs"), "{query}");
        }
    }
    #[test]
    fn routing_matches_topics_without_expanding_web_or_time_filters() {
        let deep = json!({"mode":"deep"});
        assert!(select("alopecia tratamiento evidencia", &deep).contains(&"europepmc"));
        assert!(select("rust database API", &deep).contains(&"stackexchange"));
        assert!(select("stackoverflow NullReferenceException", &deep).contains(&"stackexchange"));
        assert!(!select("reactive arthritis treatment", &deep).contains(&"npm"));
        assert!(select("React state hooks", &deep).contains(&"npm"));
        assert_eq!(
            select("World Bank climate datasets", &deep)[0],
            "worldbankdocs"
        );
        assert!(select("climate datasets", &deep).contains(&"datacite"));
        assert!(select("historia libros", &deep).contains(&"internetarchive"));
        assert!(!select("tratamiento capilar", &deep).contains(&"stackexchange"));
        assert!(select("rust", &json!({"mode":"web"})).is_empty());
        assert!(select("rust", &json!({"mode":"deep","freshness":"week"})).is_empty());
        assert!(select("clinical software dataset history research", &deep).len() <= 6);
    }
    #[test]
    fn wikipedia_language_and_catalog_payload_caps_are_explicit() {
        let request = build(
            "wikipedia",
            &json!({}),
            "tema",
            50,
            &json!({"lang":"es-MX"}),
        )
        .unwrap();
        let url = Url::parse(&request.url).unwrap();
        assert_eq!(url.host_str(), Some("es.wikipedia.org"));
        assert!(url.query_pairs().any(|(k, v)| k == "gsrlimit" && v == "8"));
        assert!(build(
            "wikipedia",
            &json!({}),
            "tema",
            1,
            &json!({"lang":"evil.test/path"})
        )
        .is_err());
        let rows = normalize("hackernews", &json!({"hits":vec![json!({"title":"Story","objectID":"123","url":"https://example.org","story_text":"Comment by submitter"}); 12]})).unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(
            rows[0]["evidence_url"],
            "https://news.ycombinator.com/item?id=123"
        );
        assert!(normalize("stackexchange", &json!({"items":[],"error_id":502})).is_err());
        assert!(normalize("wikipedia", &json!({"batchcomplete":true}))
            .unwrap()
            .is_empty());
    }
}
