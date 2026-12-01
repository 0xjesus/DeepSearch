use crate::jobs::{canonical, normalized};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
fn space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn plain(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\`*_{}[]<>#!|".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
pub fn validate_claim(claim: &Value, sources: &[Value]) -> Option<Value> {
    let sid = claim["source_id"].as_str()?;
    let text = claim["text"].as_str()?.trim();
    let quote = space(claim["quote"].as_str()?);
    if text.is_empty()
        || text.chars().count() > 2500
        || !(8..=2000).contains(&quote.chars().count())
    {
        return None;
    }
    let source = sources
        .iter()
        .find(|s| s["source_id"] == sid && s["status"] == "read")?;
    let content = space(source["text"].as_str()?);
    let start = content.find(&quote)?;
    let char_start = content[..start].chars().count();
    Some(
        json!({"text":text,"quote":quote,"source_id":sid,"source_start":char_start,"source_end":char_start+quote.chars().count(),"kind":claim["kind"].as_str().unwrap_or("claim")}),
    )
}
pub fn relevant_chunks(question: &str, text: &str, limit: usize) -> String {
    let terms = terms(question);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let mut chunks = (0..chars.len())
        .step_by(2000)
        .map(|i| {
            let t = chars[i..(i + 2200).min(chars.len())]
                .iter()
                .collect::<String>();
            let score = terms.intersection(&self::terms(&t)).count();
            (score, i, t)
        })
        .collect::<Vec<_>>();
    chunks.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    chunks.truncate((limit / 2200).max(1));
    chunks.sort_by_key(|c| c.1);
    chunks
        .into_iter()
        .map(|x| x.2)
        .collect::<Vec<_>>()
        .join("\n\n")
        .chars()
        .take(limit)
        .collect()
}
fn terms(text: &str) -> HashSet<String> {
    normalized(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| {
            s.chars().count() > 2
                && !matches!(
                    *s,
                    "the"
                        | "and"
                        | "for"
                        | "con"
                        | "los"
                        | "las"
                        | "una"
                        | "que"
                        | "del"
                        | "por"
                        | "para"
                )
        })
        .map(str::to_owned)
        .collect()
}
pub fn rank(question: &str, candidates: &mut [Value]) {
    let t = terms(question);
    candidates.sort_by_cached_key(|c| {
        let words = terms(&format!(
            "{} {}",
            c["title"].as_str().unwrap_or(""),
            c["snippet"]
                .as_str()
                .or(c["description"].as_str())
                .unwrap_or("")
        ));
        std::cmp::Reverse(t.intersection(&words).count())
    });
}
pub fn site_allowed(query: &str, raw: &str) -> bool {
    crate::providers::SiteFilter::new(query, None).allows(raw)
}
/// Compact an unanswered question without inventing topics or widening site restrictions.
pub fn fallback_queries(question: &str) -> Vec<String> {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tokens = TOKENS.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)-?site:(?:"[^"]+"|[^\s)]+)|"[^"]+"|[\p{L}\p{N}][\p{L}\p{N}_.:/+-]*"#,
        )
        .unwrap()
    });
    let mut compact = Vec::<String>::new();
    let mut seen = HashSet::new();
    for matched in tokens.find_iter(question) {
        let token = matched
            .as_str()
            .trim_end_matches(['.', ',', ';', '?', '!'])
            .to_string();
        let lower = token.to_lowercase();
        let operator = lower.starts_with("site:") || lower.starts_with("-site:") || token == "OR";
        if operator
            || (!matches!(
                lower.as_str(),
                "qué"
                    | "que"
                    | "es"
                    | "son"
                    | "y"
                    | "o"
                    | "cómo"
                    | "como"
                    | "se"
                    | "su"
                    | "sus"
                    | "un"
                    | "una"
                    | "el"
                    | "la"
                    | "los"
                    | "las"
                    | "de"
                    | "del"
                    | "en"
                    | "con"
                    | "por"
                    | "para"
                    | "a"
                    | "al"
                    | "cuál"
                    | "cual"
                    | "cuáles"
                    | "cuales"
                    | "cuándo"
                    | "cuando"
                    | "dónde"
                    | "donde"
                    | "consulta"
                    | "consultar"
                    | "buscar"
                    | "busca"
                    | "exclusivamente"
                    | "solamente"
                    | "solo"
                    | "únicamente"
                    | "documentación"
                    | "documentacion"
                    | "oficial"
                    | "oficiales"
                    | "fuentes"
                    | "primarias"
                    | "usando"
                    | "utilizando"
                    | "explica"
                    | "explicar"
                    | "necesito"
                    | "quiero"
                    | "what"
                    | "is"
                    | "are"
                    | "and"
                    | "or"
                    | "how"
                    | "do"
                    | "does"
                    | "the"
                    | "an"
                    | "of"
                    | "in"
                    | "on"
                    | "for"
                    | "to"
                    | "with"
                    | "its"
                    | "it"
                    | "which"
                    | "when"
                    | "where"
                    | "can"
                    | "please"
                    | "search"
                    | "find"
                    | "only"
                    | "exclusively"
                    | "official"
                    | "documentation"
                    | "sources"
                    | "primary"
                    | "using"
                    | "explain"
            ) && seen.insert(lower))
        {
            compact.push(token);
        }
    }
    if compact.iter().any(|t| t == "OR") {
        let query = compact.join(" ");
        return if query.chars().count() <= 180
            && compact
                .iter()
                .any(|t| t != "OR" && !t.to_lowercase().contains("site:"))
        {
            vec![query]
        } else {
            vec![]
        };
    }
    let (operators, mut terms): (Vec<_>, Vec<_>) = compact.into_iter().partition(|t| {
        t.to_lowercase().starts_with("site:") || t.to_lowercase().starts_with("-site:")
    });
    let suffix = operators.join(" ");
    if suffix.chars().count() >= 180 {
        return vec![];
    }
    let render = |terms: &[String]| {
        let mut parts = terms.to_vec();
        parts.extend(operators.clone());
        parts.join(" ")
    };
    // Keep the topic, proper names, acronyms and numbers before trimming filler context.
    while !terms.is_empty() && render(&terms).chars().count() > 180 {
        let removable = (1..terms.len())
            .rev()
            .find(|&i| !terms[i].chars().any(|c| c.is_uppercase() || c.is_numeric()));
        match removable {
            Some(i) => {
                terms.remove(i);
            }
            None => {
                terms.pop();
            }
        }
    }
    if terms.is_empty() {
        return vec![];
    }
    let mut queries = vec![render(&terms)];
    for i in (1..terms.len())
        .filter(|&i| !terms[i].chars().any(char::is_numeric))
        .take(2)
    {
        let mut variant = terms.clone();
        variant.remove(i);
        let query = render(&variant);
        if !queries.contains(&query) {
            queries.push(query);
        }
    }
    queries
}
fn safe_url(raw: &str) -> Option<String> {
    canonical(raw)?;
    Some(
        raw.replace('(', "%28")
            .replace(')', "%29")
            .replace('<', "%3C")
            .replace('>', "%3E")
            .replace(' ', "%20")
            .replace('\\', "%5C")
            .replace('\n', "%0A")
            .replace('\r', "%0D"),
    )
}
/// Split one long keyword plan into shorter queries; metasearch engines rarely
/// match a long list of terms as a whole.
pub fn plan_queries(question: &str) -> Vec<String> {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tokens = TOKENS.get_or_init(|| regex::Regex::new(r#""[^"]+"|\S+"#).unwrap());
    let mut queries = fallback_queries(question);
    let Some(first) = queries.first().cloned() else {
        return queries;
    };
    if first.contains(" OR ") {
        return queries;
    }
    let (operators, terms): (Vec<_>, Vec<_>) = tokens
        .find_iter(&first)
        .map(|m| m.as_str().to_owned())
        .partition(|t| {
            let t = t.to_lowercase();
            t.starts_with("site:") || t.starts_with("-site:")
        });
    // Short windows go right after the full query, ahead of the long variants.
    let mut windows = Vec::new();
    if terms.len() > 6 {
        for start in (0..terms.len()).step_by(3) {
            let end = (start + 5).min(terms.len());
            if end - start < 3 {
                break;
            }
            let mut parts = terms[start..end].to_vec();
            parts.extend(operators.iter().cloned());
            windows.push(parts.join(" "));
            if end == terms.len() {
                break;
            }
        }
    }
    queries.splice(1..1, windows);
    let mut seen = HashSet::new();
    queries.retain(|q| seen.insert(normalized(q)));
    queries.truncate(12);
    queries
}
/// Up to `max` literal passages of `text` that share the most terms with the
/// question, in document order. Each passage is whitespace-normalized and cut
/// at a word boundary, so it remains a verbatim quote of the normalized text.
pub fn excerpts(question: &str, text: &str, max: usize) -> Vec<String> {
    const TARGET: usize = 700;
    let wanted = terms(question);
    let mut passages: Vec<String> = Vec::new();
    let mut current = String::new();
    for block in text.split("\n\n").map(space).filter(|b| !b.is_empty()) {
        if !current.is_empty() && current.chars().count() + block.chars().count() > TARGET {
            passages.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&block);
        while current.chars().count() > TARGET {
            let head_end = current
                .char_indices()
                .nth(TARGET)
                .map_or(current.len(), |(i, _)| i);
            let cut = current[..head_end]
                .rfind(' ')
                .filter(|&i| i > head_end / 2)
                .unwrap_or(head_end);
            let rest = current[cut..].trim_start().to_owned();
            passages.push(current[..cut].trim_end().to_owned());
            current = rest;
        }
    }
    if !current.is_empty() {
        passages.push(current);
    }
    let mut scored: Vec<(usize, usize)> = passages
        .iter()
        .enumerate()
        .filter(|(_, p)| p.chars().count() >= 40)
        .map(|(i, p)| (wanted.intersection(&terms(p)).count(), i))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let best = scored.first().map_or(0, |s| s.0);
    let mut chosen: Vec<usize> = scored
        .into_iter()
        .filter(|(score, _)| *score > 0 || best == 0)
        .take(if best == 0 { 1 } else { max })
        .map(|(_, i)| i)
        .collect();
    chosen.sort_unstable();
    chosen.into_iter().map(|i| passages[i].clone()).collect()
}
pub fn build_report(
    job: &Value,
    sources: &[Value],
    claims: &[Value],
    status: &str,
    reason: &str,
) -> Value {
    let source_map: HashMap<&str, &Value> = sources
        .iter()
        .filter(|s| s["url"].as_str().and_then(safe_url).is_some())
        .filter_map(|s| Some((s["source_id"].as_str()?, s)))
        .collect();
    let mut valid = Vec::new();
    for c in claims {
        if let (Some(id), Some(mut checked)) = (c["claim_id"].as_str(), validate_claim(c, sources))
        {
            if source_map.contains_key(checked["source_id"].as_str().unwrap_or("")) {
                checked["claim_id"] = json!(id);
                valid.push(checked);
            }
        }
    }
    let mut used: Vec<&str> = Vec::new();
    for s in sources {
        let sid = s["source_id"].as_str().unwrap_or("");
        if valid.iter().any(|c| c["source_id"] == sid) && !used.contains(&sid) {
            used.push(sid);
        }
    }
    let mut lines = vec![
        format!("# {}", plain(job["question"].as_str().unwrap_or(""))),
        String::new(),
        format!(
            "Estado: {status}. Motivo de cierre: {reason}. Ronda: {}.",
            job["round"]
        ),
        String::new(),
    ];
    if valid.is_empty() {
        lines.extend([
            "No se obtuvo evidencia suficiente para responder.".into(),
            String::new(),
        ]);
    } else {
        lines.extend([
            "Dossier de evidencia: extractos literales verificados de las fuentes leídas, agrupados por fuente. DeepSearch no usa modelos ni redacta conclusiones; la síntesis corresponde a quien consulta este dossier.".into(),
            String::new(),
        ]);
    }
    // Without a model nothing judges what is still open: the question is
    // pending exactly when no verified excerpt was found.
    let gaps = if valid.is_empty() {
        vec![job["question"].clone()]
    } else {
        Vec::new()
    };
    if !gaps.is_empty() {
        lines.extend(["## Preguntas pendientes".into(), String::new()]);
        for g in &gaps {
            if let Some(g) = g.as_str() {
                lines.push(format!("- {}", plain(g)));
            }
        }
        lines.push(String::new());
    }
    let source_coverage = sources.iter().map(|s| {
        let sid = s["source_id"].as_str().unwrap_or("");
        let excerpts = valid.iter().filter(|c| c["source_id"] == sid).count();
        json!({"source_id":s["source_id"],"url":s["url"],"title":s["title"],"status":s["status"],
            "metadata_only":s["metadata_only"]==true,"evidence_kind":s["evidence_kind"],"truncated":s["truncated"]==true,
            "validated_claims":excerpts,"cited_claims":excerpts,"cited":excerpts>0})
    }).collect::<Vec<_>>();
    let read_without = source_coverage
        .iter()
        .filter(|s| s["status"] == "read" && s["cited"] == false)
        .collect::<Vec<_>>();
    let coverage = json!({
        "sources_discovered":sources.len(),
        "sources_read":sources.iter().filter(|s| s["status"]=="read").count(),
        "sources_with_claims":used.len(),
        "sources_cited":used.len(),
        "metadata_only_read":sources.iter().filter(|s| s["status"]=="read" && s["metadata_only"]==true).count(),
        "metadata_only_cited":source_coverage.iter().filter(|s| s["cited"]==true && s["metadata_only"]==true).count(),
        "read_uncited_source_ids":read_without.iter().map(|s| s["source_id"].clone()).collect::<Vec<_>>(),
        "validated_claims":valid.len(),"cited_claims":valid.len(),
        "uncited_claim_ids":[],
        "paragraphs":0
    });
    lines.extend([
        "## Cobertura de la evidencia".into(), String::new(),
        format!("Se localizaron {} fuentes, se leyeron {} y {} aportaron {} extractos verificados. {} fuentes leídas contienen solo resúmenes o metadatos.",
            coverage["sources_discovered"],coverage["sources_read"],coverage["sources_cited"],coverage["validated_claims"],coverage["metadata_only_read"]),
        String::new()
    ]);
    if !read_without.is_empty() {
        lines.extend(["### Fuentes leídas sin extractos relevantes".into(),String::new(),
            "Estas fuentes se leyeron, pero ningún pasaje coincidió con los términos de la pregunta. Eso no demuestra que sean irrelevantes.".into(),String::new()]);
        for s in &read_without {
            let title = plain(
                s["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or(s["source_id"].as_str())
                    .unwrap_or("Fuente"),
            );
            if let Some(url) = s["url"].as_str().and_then(safe_url) {
                lines.push(format!(
                    "- [{title}]({url}){}",
                    if s["metadata_only"] == true {
                        " (solo resumen o metadatos)"
                    } else {
                        ""
                    }
                ));
            } else {
                lines.push(format!("- {title}"));
            }
        }
        lines.push(String::new());
    }
    let mut media = Vec::new();
    let mut seen_media = std::collections::HashSet::new();
    let mut media_truncated = false;
    for source in sources.iter().filter(|s| s["status"] == "read") {
        for item in crate::extraction::normalize_media(
            source["media"].as_array().map(Vec::as_slice).unwrap_or(&[]),
            source["url"].as_str().unwrap_or(""),
            source["source_id"].as_str().unwrap_or(""),
        ) {
            let key = (
                item["kind"].as_str().unwrap().to_owned(),
                item["url"].as_str().unwrap().to_owned(),
            );
            if seen_media.insert(key) {
                if media.len() < 120 {
                    media.push(item);
                } else {
                    media_truncated = true;
                }
            }
        }
    }
    let mut citations = Vec::new();
    let mut definitions = Vec::new();
    if !used.is_empty() {
        lines.extend(["## Fuentes y fragmentos".into(), String::new()]);
    }
    for sid in used {
        let s = source_map[sid];
        let mut quotes = Vec::new();
        for c in &valid {
            if c["source_id"] == sid && !quotes.contains(&c["quote"]) {
                quotes.push(c["quote"].clone());
            }
        }
        citations.push(json!({"source_id":sid,"url":s["url"],"title":s["title"],"quotes":quotes,"metadata_only":s["metadata_only"]==true,"evidence_kind":s["evidence_kind"],"media":crate::extraction::normalize_media(s["media"].as_array().map(Vec::as_slice).unwrap_or(&[]),s["url"].as_str().unwrap_or(""),sid)}));
        lines.push(format!(
            "- [{sid}: {}][{sid}]{}",
            plain(
                s["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(s["url"].as_str().unwrap())
            ),
            if s["metadata_only"] == true {
                " (solo resumen o metadatos; no se obtuvo el texto completo)"
            } else if s["truncated"] == true {
                " (texto recortado)"
            } else {
                ""
            }
        ));
        definitions.push(format!(
            "[{sid}]: {}",
            safe_url(s["url"].as_str().unwrap()).unwrap()
        ));
        for q in quotes {
            lines.push(format!("  > {}", plain(q.as_str().unwrap())));
        }
    }
    if let Some(d) = job["degraded"].as_array().filter(|d| !d.is_empty()) {
        lines.push(format!(
            "\nLimitaciones: {}.",
            d.iter()
                .filter_map(Value::as_str)
                .map(plain)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines.push(String::new());
    lines.extend(definitions);
    json!({"title":null,"report":lines.join("\n").trim().to_owned()+"\n","citations":citations,"media":media,"media_truncated":media_truncated,"gaps":gaps,"stop_reason":reason,"status":status,"deterministic":true,"coverage":coverage,"source_coverage":source_coverage,"unintegrated_claims":[]})
}
#[cfg(test)]
mod tests {
    #[test]
    fn report_media_deduplicates_and_discloses_capping() {
        let mut sources = (0..121).map(|i| json!({"source_id":format!("s{i}"),"status":"read","url":"https://example.com/article","media":[{"kind":"image","url":format!("https://example.com/chart{i}.jpg")}]})).collect::<Vec<_>>();
        sources.push(sources[0].clone());
        let out = build_report(
            &json!({"question":"Charts"}),
            &sources,
            &[],
            "completed",
            "complete",
        );
        assert_eq!(out["media"].as_array().unwrap().len(), 120);
        assert_eq!(out["media_truncated"], true);
        sources.truncate(2);
        sources[1]["status"] = json!("failed");
        let out = build_report(
            &json!({"question":"Charts"}),
            &sources,
            &[],
            "completed",
            "complete",
        );
        assert_eq!(out["media"].as_array().unwrap().len(), 1);
        assert_eq!(out["media_truncated"], false);
    }
    #[test]
    fn dossier_groups_verified_excerpts_by_source_and_exposes_coverage() {
        let sources = vec![
            json!({"source_id":"s1","status":"read","text":"The first observation is supported. A separate observation.","url":"https://example.com/one","title":"Study one"}),
            json!({"source_id":"s2","status":"read","text":"The second observation is supported.","url":"https://example.com/two","title":"Study two","metadata_only":true,"evidence_kind":"abstract"}),
            json!({"source_id":"s3","status":"read","text":"Unrelated evidence should not be forced into the answer.","url":"https://example.com/three","title":"Unrelated"}),
            json!({"source_id":"s4","status":"failed","url":"https://example.com/four","title":"Unavailable"}),
        ];
        let claims = vec![
            json!({"claim_id":"c1","source_id":"s1","text":"Extracto literal: The first observation is supported.","quote":"The first observation is supported.","kind":"excerpt"}),
            json!({"claim_id":"c2","source_id":"s2","text":"Extracto literal: The second observation is supported.","quote":"The second observation is supported.","kind":"excerpt"}),
            json!({"claim_id":"c3","source_id":"s1","text":"Extracto literal: A separate observation.","quote":"A separate observation.","kind":"excerpt"}),
            json!({"claim_id":"c4","source_id":"s1","text":"Invented","quote":"A fabricated quotation"}),
        ];
        let out = build_report(
            &json!({"question":"Compare the evidence","round":2,"gaps":["Stale model gap"]}),
            &sources,
            &claims,
            "done",
            "convergence",
        );
        let text = out["report"].as_str().unwrap();
        assert_eq!(out["deterministic"], true);
        assert!(text.contains("Dossier de evidencia"));
        assert!(!text.contains("fabricated"));
        assert_eq!(out["coverage"]["sources_discovered"], 4);
        assert_eq!(out["coverage"]["sources_read"], 3);
        assert_eq!(out["coverage"]["sources_cited"], 2);
        assert_eq!(out["coverage"]["validated_claims"], 3);
        assert_eq!(out["coverage"]["metadata_only_cited"], 1);
        assert_eq!(out["coverage"]["read_uncited_source_ids"], json!(["s3"]));
        assert_eq!(
            out["citations"][0]["quotes"],
            json!(["The first observation is supported.", "A separate observation."])
        );
        assert_eq!(text.matches("The first observation is supported.").count(), 1);
        assert!(text.contains("Fuentes leídas sin extractos relevantes"));
        assert!(text.contains("https://example.com/three"));
        assert_eq!(out["unintegrated_claims"], json!([]));
        assert_eq!(out["gaps"], json!([]));
        assert!(!text.contains("Stale model gap"));
        let empty = build_report(
            &json!({"question":"Q","gaps":[]}),
            &sources,
            &[],
            "partial",
            "insufficient_evidence",
        );
        assert_eq!(empty["gaps"], json!(["Q"]));
        assert!(empty["report"]
            .as_str()
            .unwrap()
            .contains("No se obtuvo evidencia suficiente"));
    }
    #[test]
    fn excerpts_are_relevant_literal_and_bounded() {
        let text = format!(
            "{}\n\nQuantum processor fidelity reached a new benchmark in 2026.\n\n{}\n\nThe processor fidelity result was independently replicated.",
            "Filler paragraph about cooking. ".repeat(40),
            "Weather today is mild and calm. ".repeat(40)
        );
        let found = excerpts("quantum processor fidelity", &text, 3);
        assert!(!found.is_empty() && found.len() <= 3);
        assert!(found.iter().any(|e| e.contains("Quantum processor fidelity")));
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for e in &found {
            assert!(e.chars().count() <= 700);
            assert!(normalized.contains(e.as_str()), "{e}");
            assert!(validate_claim(
                &json!({"text":format!("Extracto literal: {e}"),"quote":e,"source_id":"s1"}),
                &[json!({"source_id":"s1","status":"read","text":text})]
            )
            .is_some());
        }
        let none = excerpts(
            "unmatched topic words",
            "Plain text that shares nothing at all with the question asked here.",
            3,
        );
        assert_eq!(none.len(), 1);
    }
    #[test]
    fn plan_splits_long_keyword_lists_and_keeps_site_filters() {
        let q = "Bares foros Ciudad México programan bandas tributo rock metal agenda 2026 contacto booking site:example.mx";
        let plan = plan_queries(q);
        assert!(plan.len() > 1 && plan.len() <= 12, "{plan:?}");
        assert!(plan.iter().all(|p| p.contains("site:example.mx")), "{plan:?}");
        assert!(plan[1..5]
            .iter()
            .all(|p| p.split_whitespace().count() <= 6), "{plan:?}");
        assert_eq!(plan_queries("Rust async"), fallback_queries("Rust async"));
    }
    #[test]
    fn fallback_never_widens_site_constraints() {
        let question = "Compare SearXNG API JSON (site:docs.searxng.org OR site:github.com/searxng) -site:ads.docs.searxng.org";
        let queries = super::fallback_queries(question);
        assert!(!queries.is_empty());
        for query in queries {
            let f = crate::providers::SiteFilter::new(&query, None);
            assert!(f.allows("https://docs.searxng.org/dev/search_api.html"));
            assert!(f.allows("https://github.com/searxng/searxng"));
            assert!(!f.allows("https://github.com/unrelated/repo"));
            assert!(!f.allows("https://ads.docs.searxng.org/article"));
            assert!(!f.allows("https://example.org/article"));
            assert!(query.contains(" OR "));
        }
    }
    #[test]
    fn fallback_is_bounded_and_preserves_numbers_and_exclusions() {
        let question = format!(
            "SearXNG 2026 {} site:docs.searxng.org -site:ads.docs.searxng.org",
            (0..100)
                .map(|i| format!("context{} ", (b'a' + (i % 26) as u8) as char))
                .collect::<String>()
        );
        let queries = super::fallback_queries(&question);
        assert!(!queries.is_empty());
        assert!(queries.len() <= 3);
        for query in queries {
            assert!(query.chars().count() <= 180);
            assert!(query.contains("2026"));
            assert!(query.contains("site:docs.searxng.org"));
            assert!(query.contains("-site:ads.docs.searxng.org"));
        }
        assert!(super::fallback_queries("Please search only official documentation").is_empty());
    }
    use super::*;
    #[test]
    fn rejects_forged_quotes() {
        let sources = vec![
            json!({"source_id":"s1","status":"read","text":"Verified evidence exists here.","url":"https://example.com","title":"Evidence"}),
        ];
        assert!(validate_claim(
            &json!({"text":"Invented","source_id":"s1","quote":"A fabricated quotation"}),
            &sources
        )
        .is_none());
        assert!(validate_claim(
            &json!({"text":"Evidence exists","source_id":"s1","quote":"Verified evidence exists here."}),
            &sources
        )
        .is_some());
    }
    #[test]
    fn sites_are_strict() {
        assert!(site_allowed(
            "topic site:example.com/docs",
            "https://sub.example.com/docs/a"
        ));
        for url in [
            "https://example.com.evil.test/docs",
            "https://example.com/docsevil",
            "https://evil.test/docs",
            "https://user@example.com/docs",
        ] {
            assert!(!site_allowed("site:example.com/docs", url));
        }
        assert!(!site_allowed("site:!!!", "https://example.com"));
    }
    #[test]
    fn selects_relevant_late_chunks() {
        let text =
            "irrelevant filler ".repeat(3000) + "\nQuantum processor fidelity benchmark evidence.";
        assert!(relevant_chunks("quantum processor fidelity", &text, 4400)
            .contains("Quantum processor"));
    }
}
