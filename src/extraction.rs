//! Bounded, offline HTML main-content extraction. This parser never executes scripts.
use dom_query::Document;
use dom_smoothie::{Config, Readability, TextMode};
use serde_json::{json, Value};
use std::collections::HashSet;

pub const MAX_MEDIA: usize = 24;

/// Normalize observed media and assign provenance from the containing source.
/// This checks URL syntax and literal private destinations, without DNS or downloads.
pub fn normalize_media(items: &[Value], source_url: &str, source_id: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items.iter().take(256) {
        let Some(kind @ ("image" | "video" | "audio")) = item["kind"].as_str() else {
            continue;
        };
        let Some(url) = item["url"]
            .as_str()
            .and_then(|raw| media_url(raw, source_url))
        else {
            continue;
        };
        if !seen.insert((kind.to_owned(), url.clone())) {
            continue;
        }
        let mut entry = json!({"kind":kind,"url":url,"source_url":source_url,"source_id":source_id,
            "title":short(item["title"].as_str().unwrap_or(""), 500),
            "caption":short(item["caption"].as_str().unwrap_or(""), 1500)});
        if let Some(thumbnail) = item["thumbnail_url"]
            .as_str()
            .and_then(|raw| media_url(raw, source_url))
        {
            entry["thumbnail_url"] = json!(thumbnail);
        }
        out.push(entry);
        if out.len() == MAX_MEDIA {
            break;
        }
    }
    out
}

fn short(value: &str, limit: usize) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn media_url(raw: &str, source_url: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4096 || raw.starts_with('#') {
        return None;
    }
    let resolved = url::Url::parse(source_url).ok()?.join(raw).ok()?;
    let mut safe = crate::public_web::target(resolved.as_str()).ok()?;
    safe.set_fragment(None);
    Some(safe.into())
}

/// Additive media-aware API; the original text-only extractor remains compatible.
pub fn extract_with_media(html: &str, source_url: &str) -> Result<(String, Vec<Value>), String> {
    let text = extract_at_url(html, Some(source_url))?;
    // Text validation above also enforces byte/element bounds and rejects challenges.
    let doc = Document::from(html);
    let page_title = short(&doc.select("title").first().text(), 500);
    let mut candidates = Vec::new();
    preserve_content_containers(&doc);
    remove_subscription_panels(&doc);
    doc.select("nav, footer, header, aside, [role=navigation], script, style, noscript, form, [hidden], [aria-hidden=true]").remove();
    let scope = if !doc.select("article").is_empty() {
        doc.select("article")
    } else if !doc.select("main").is_empty() {
        doc.select("main")
    } else {
        doc.select("body")
    };
    for node in scope
        .select("img, video, audio, source, iframe")
        .iter()
        .take(256)
    {
        let attr = |name| node.attr(name).map(|v| v.to_string()).unwrap_or_default();
        let figure = node.ancestors(None).filter("figure").first();
        let caption = short(&figure.select("figcaption").text(), 1500);
        let mut title = attr("title");
        let mut thumbnail = String::new();
        let (kind, raw) = if node.is("img") {
            let identity =
                format!("{} {} {}", attr("class"), attr("id"), attr("src")).to_lowercase();
            let tiny = ["width", "height"].iter().any(|name| {
                attr(name)
                    .trim_end_matches("px")
                    .parse::<u32>()
                    .is_ok_and(|n| n < 80)
            });
            if tiny
                || identity
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| {
                        matches!(
                            word,
                            "logo"
                                | "logos"
                                | "icon"
                                | "icons"
                                | "avatar"
                                | "pixel"
                                | "tracking"
                                | "spacer"
                                | "badge"
                                | "emoji"
                                | "spinner"
                        )
                    })
            {
                continue;
            }
            if title.is_empty() {
                title = attr("alt");
            }
            let raw = ["data-src", "data-original", "src"]
                .iter()
                .map(|name| attr(name))
                .find(|s| media_url(s, source_url).is_some())
                .unwrap_or_else(|| {
                    [attr("data-srcset"), attr("srcset")]
                        .iter()
                        .flat_map(|set| set.split(','))
                        .filter_map(|part| {
                            let mut words = part.split_whitespace();
                            let raw = words.next()?;
                            media_url(raw, source_url)?;
                            let size = words
                                .next()
                                .unwrap_or("1x")
                                .trim_end_matches(['w', 'x'])
                                .parse::<f64>()
                                .unwrap_or(0.0);
                            Some((raw.to_owned(), size))
                        })
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                        .map(|(raw, _)| raw)
                        .unwrap_or_default()
                });
            ("image", raw)
        } else if node.is("video, audio, source") {
            let player = if node.is("source") {
                node.parent()
            } else {
                node.clone()
            };
            if !player.is("video, audio") {
                continue;
            }
            if title.is_empty() {
                title = player
                    .attr("title")
                    .map(|v| v.to_string())
                    .unwrap_or_default();
            }
            thumbnail = player
                .attr("poster")
                .map(|v| v.to_string())
                .unwrap_or_default();
            (
                if player.is("video") { "video" } else { "audio" },
                attr("src"),
            )
        } else {
            let raw = attr("src");
            let Some(resolved) = media_url(&raw, source_url).and_then(|u| url::Url::parse(&u).ok())
            else {
                continue;
            };
            let host = resolved.host_str().unwrap_or("");
            let youtube = [
                "youtube.com",
                "www.youtube.com",
                "www.youtube-nocookie.com",
                "youtube-nocookie.com",
            ]
            .contains(&host)
                && resolved.path().starts_with("/embed/");
            let vimeo = host == "player.vimeo.com" && resolved.path().starts_with("/video/");
            if !youtube && !vimeo {
                continue;
            }
            ("video", raw)
        };
        candidates.push(json!({"kind":kind,"url":raw,"title":title,"caption":caption,"thumbnail_url":thumbnail}));
    }
    // Open Graph is a fallback after article media, so figure captions win deduplication.
    for node in doc.select("meta[property]").iter().take(256) {
        let property = node
            .attr("property")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = match property.as_str() {
            "og:image" | "og:image:url" | "og:image:secure_url" => "image",
            "og:video" | "og:video:url" | "og:video:secure_url" => "video",
            "og:audio" | "og:audio:url" | "og:audio:secure_url" => "audio",
            _ => continue,
        };
        let raw = node.attr("content").unwrap_or_default().to_string();
        candidates.push(json!({"kind":kind,"url":raw,"title":page_title,"caption":""}));
    }
    Ok((text, normalize_media(&candidates, source_url, "")))
}

/// Maximum UTF-8 input bytes accepted before allocating a DOM.
pub const MAX_HTML_BYTES: usize = 2_000_000;
/// Maximum markup tokens before parsing and DOM elements during extraction.
pub const MAX_ELEMENTS: usize = 50_000;

/// Keep semantic article content before removing site chrome. Some server-rendered
/// sites wrap the entire page in a form; that wrapper is not a search/login form.
fn preserve_content_containers(document: &Document) {
    for form in document.select("form").iter() {
        if !form.select("article, main").is_empty() {
            form.rename("div");
        }
    }
    // An article footer may contain evidence or a bibliography. Site footers
    // still get removed; these sections remain subject to Readability scoring.
    document.select("article footer").rename("section");
}

/// Signup copy is chrome even when the text sits outside its form. On empty
/// JavaScript catalogues it can otherwise be the longest readable paragraph.
fn remove_subscription_panels(document: &Document) {
    for panel in document
        .select("[id*=newsletter], [class*=newsletter]")
        .iter()
    {
        // Preserve articles about newsletters and wrappers around real content.
        if panel.is("html, body, main, article")
            || !panel.ancestors(None).filter("article").is_empty()
            || !panel.select("article, main").is_empty()
        {
            continue;
        }
        if !panel.select("form input[type=email]").is_empty() {
            panel.remove();
        }
    }
}

/// Extract readable main content as Markdown, or explain why it is unusable.
/// The function performs no network requests and does not execute JavaScript.
pub fn extract(html: &str) -> Result<String, String> {
    extract_at_url(html, None)
}

fn extract_at_url(html: &str, source_url: Option<&str>) -> Result<String, String> {
    if html.len() > MAX_HTML_BYTES {
        return Err("HTML exceeds extraction byte limit".into());
    }
    if html.bytes().filter(|b| *b == b'<').count() > MAX_ELEMENTS {
        return Err("HTML exceeds extraction element limit".into());
    }
    if html.trim().is_empty() {
        return Err("Empty HTML".into());
    }
    let document = Document::from(html);
    if document.select("*").length() > MAX_ELEMENTS {
        return Err("HTML exceeds extraction element limit".into());
    }
    preserve_content_containers(&document);
    remove_subscription_panels(&document);
    // Remove site chrome before scoring, after preserving semantic article containers.
    document
        .select("nav, footer, [role=navigation], script, style, noscript, form")
        .remove();
    let body = document.select("body").text().to_lowercase();
    // A redirected account-verification route is not the requested source.
    // Match the actual route, not a query parameter or a documentation slug.
    let account_verification = source_url
        .and_then(|raw| url::Url::parse(raw).ok())
        .is_some_and(|url| url.path().trim_end_matches('/') == "/gz/account-verification");
    if account_verification && body.chars().count() < 2_000 {
        return Err("Account-verification interstitial".into());
    }
    let challenge_heading = ["title", "h1"].iter().any(|selector| {
        let heading = document.select(selector).text().to_lowercase();
        let heading = heading
            .split('|')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(['.', '!']);
        [
            "just a moment",
            "verify you are human",
            "access denied",
            "request blocked",
            "robot check",
            "attention required",
            "checking your browser",
            "client challenge",
        ]
        .contains(&heading)
    });
    let challenge_body = [
        "enable javascript and cookies",
        "checking your browser before",
        "complete the captcha",
        "verify you are human",
        "request blocked",
        "blocked by robots.txt",
        "you have been blocked",
        "cloudflare ray id",
        "a required part of this site couldn’t load",
        "a required part of this site couldn't load",
    ]
    .iter()
    .any(|marker| body.contains(marker));
    // Require both an interstitial heading and a short challenge body. An article
    // discussing CAPTCHAs must not be rejected merely for mentioning the term.
    if challenge_heading && challenge_body && body.chars().count() < 2_000 {
        return Err("Blocked or browser-challenge page".into());
    }
    let mut source_heading = String::new();
    for selector in ["article h1, main h1", "article h2, main h2", "h1"] {
        let candidate = document
            .select(selector)
            .first()
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !candidate.is_empty() {
            source_heading = candidate;
            break;
        }
    }
    let config = Config {
        max_elements_to_parse: MAX_ELEMENTS,
        char_threshold: 140,
        text_mode: TextMode::Markdown,
        ..Config::default()
    };
    let mut reader = Readability::with_document(document, source_url, Some(config))
        .map_err(|e| format!("HTML parser: {e}"))?;
    let article = reader
        .parse()
        .map_err(|e| format!("No readable main content: {e}"))?;
    let selected = Document::from(article.content.as_ref());
    let total_chars = selected.select("*").first().text().chars().count();
    let link_chars = selected.select("a").text().chars().count();
    if total_chars > 0 && link_chars as f64 / total_chars as f64 > 0.8 {
        return Err("Main content is predominantly a link menu".into());
    }
    let text = article.text_content.trim().to_string();
    let words = text
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphabetic))
        .count();
    if text.chars().count() < 100 || words < 15 {
        return Err("Insufficient readable main content".into());
    }
    let title = if source_heading.is_empty() {
        article
            .title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        source_heading
    };
    // Validate body quality before adding metadata so a long title cannot turn
    // an empty page into a successful extraction.
    if !title.is_empty() && title.chars().count() <= 500 {
        let extracted_heading = selected
            .select("h1")
            .first()
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if extracted_heading != title {
            let escaped: String = title
                .chars()
                .flat_map(|ch| {
                    if "\\`*_[]#<>".contains(ch) {
                        vec!['\\', ch]
                    } else {
                        vec![ch]
                    }
                })
                .collect();
            return Ok(format!("# {escaped}\n\n{text}"));
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_media_with_captions_resolved_urls_and_no_layout_noise() {
        let html = ARTICLE.replace("<html>", "<html><head><meta property='og:image' content='/hero.jpg'></head>")
            .replace("NOISY MENU", "NOISY MENU<img src='/nav.jpg'>")
            .replace("</article>", r#"<figure><img src="../chart.jpg" alt="Reservoir levels" width="640"><figcaption>Measured water levels.</figcaption></figure>
                <img src="../chart.jpg"><img src="/pixel.gif" width="1" height="1"><img class="site-logo" src="/logo.png">
                <img src="http://127.0.0.1/private"><img src="data:image/png;base64,abc"><img src="http://localhost/private">
                <video poster="/poster.jpg" title="Inspection"><source src="/tour.mp4" type="video/mp4"></video>
                <audio src="/interview.mp3" title="Operator interview"></audio>
                <iframe src="https://www.youtube.com/embed/real-id" title="Tank demonstration"></iframe>
                <iframe src="https://unrelated.example/ad"></iframe></article>"#);
        let (text, media) =
            extract_with_media(&html, "https://example.com/articles/water").unwrap();
        assert!(text.contains("valves each week"));
        assert_eq!(media.len(), 5, "{media:?}");
        let chart = media
            .iter()
            .find(|m| m["url"] == "https://example.com/chart.jpg")
            .unwrap();
        assert_eq!(chart["caption"], "Measured water levels.");
        assert_eq!(chart["title"], "Reservoir levels");
        assert_eq!(chart["source_url"], "https://example.com/articles/water");
        let video = media
            .iter()
            .find(|m| m["url"] == "https://example.com/tour.mp4")
            .unwrap();
        assert_eq!(video["kind"], "video");
        assert_eq!(video["thumbnail_url"], "https://example.com/poster.jpg");
        assert!(media.iter().any(|m| m["kind"] == "audio"));
    }
    #[test]
    fn media_is_bounded_and_block_pages_do_not_emit_it() {
        let images = (0..100)
            .map(|n| format!("<img src='/chart-{n}.jpg' width='800'>"))
            .collect::<String>();
        let html = ARTICLE.replace("</article>", &(images + "</article>"));
        assert_eq!(
            extract_with_media(&html, "https://example.com/")
                .unwrap()
                .1
                .len(),
            MAX_MEDIA
        );
        assert!(extract_with_media("<h1>Verify you are human</h1><p>Enable javascript and cookies</p><img src='/hero.jpg'>", "https://example.com/").is_err());
    }
    #[test]
    fn media_supports_responsive_images_and_open_graph_audio_video() {
        let html = ARTICLE.replace("<html>", "<html><head><meta property='og:video' content='/clip.mp4'><meta property='og:audio' content='/recording.mp3'></head>")
            .replace("</article>", "<img srcset='/chart-small.jpg 400w, /chart-large.jpg 1600w' alt='Chart'><iframe src='https://player.vimeo.com/video/123' title='Recorded lecture'></iframe></article>");
        let (_, media) = extract_with_media(&html, "https://example.com/article").unwrap();
        assert!(media
            .iter()
            .any(|m| m["url"] == "https://example.com/chart-large.jpg"));
        assert!(media
            .iter()
            .any(|m| m["url"] == "https://example.com/clip.mp4" && m["kind"] == "video"));
        assert!(media
            .iter()
            .any(|m| m["url"] == "https://example.com/recording.mp3" && m["kind"] == "audio"));
        assert!(media
            .iter()
            .any(|m| m["url"] == "https://player.vimeo.com/video/123"));
    }
    #[test]
    fn media_noise_filter_does_not_discard_silicon_science_images() {
        let html = ARTICLE.replace(
            "</article>",
            "<img src='/silicon-detector.jpg' alt='Silicon detector'></article>",
        );
        let (_, media) = extract_with_media(&html, "https://example.com/article").unwrap();
        assert_eq!(media.len(), 1);
    }
    const ARTICLE: &str = r#"<html><body><nav><a href='/'>NOISY MENU</a></nav><article><h1>Water storage</h1><p>Water storage helps communities maintain a reliable supply during dry months. Careful measurements of rainfall and demand let engineers plan how much water should be collected and how tanks should be maintained.</p><p>Local operators inspect valves each week and record changes in pressure. These observations help identify leaks early, reduce waste, and keep clean drinking water available throughout the year.</p><table><tr><th>Tank</th><th>Litres</th></tr><tr><td>North</td><td>2400</td></tr></table><pre><code>let litres = 2400;</code></pre></article><footer>NOISY FOOTER</footer></body></html>"#;
    #[test]
    fn extracts_article_without_navigation() {
        let text = extract(ARTICLE).unwrap();
        assert!(text.contains("Water storage"));
        assert!(text.contains("valves each week"));
        assert!(!text.contains("NOISY"));
    }
    #[test]
    fn resolves_article_links_against_the_downloaded_page_url() {
        let html = ARTICLE.replace(
            "Careful measurements",
            "<a href='../evidence/measurements'>Careful measurements</a>",
        );
        let (text, _) = extract_with_media(&html, "https://example.com/articles/water").unwrap();
        assert!(
            text.contains("[Careful measurements](https://example.com/evidence/measurements)"),
            "{text}"
        );
    }
    #[test]
    fn preserves_articles_inside_a_page_wrapper_form() {
        let html = ARTICLE
            .replace("<body>", "<body><form id='aspnetForm' method='post'><input type='hidden' name='__VIEWSTATE' value='state'>")
            .replace("</article>", "<figure><img src='/reservoir.jpg' alt='Reservoir' width='800'><figcaption>Reservoir measurement.</figcaption></figure></article>")
            .replace("</body>", "</form></body>");
        let (text, media) = extract_with_media(&html, "https://example.com/water").unwrap();
        assert!(text.contains("valves each week"), "{text}");
        assert!(!text.contains("NOISY"), "{text}");
        assert_eq!(media.len(), 1);
        assert_eq!(media[0]["url"], "https://example.com/reservoir.jpg");
    }
    #[test]
    fn preserves_article_footer_evidence_without_site_footer_noise() {
        let html = ARTICLE.replace(
            "</article>",
            "<footer><p>Evidence was collected in a six-year field study. Operators measured reservoir capacity every week and independently verified the recorded readings with calibrated instruments.</p></footer></article>",
        );
        let text = extract(&html).unwrap();
        assert!(text.contains("six-year field study"), "{text}");
        assert!(!text.contains("NOISY FOOTER"), "{text}");
    }
    #[test]
    fn preserves_table_and_code() {
        let text = extract(ARTICLE).unwrap();
        assert!(text.contains("North"));
        assert!(text.contains("2400"));
        assert!(text.contains("let litres"));
    }
    #[test]
    fn rejects_empty_and_menu_only() {
        for html in [
            "",
            "<body></body>",
            "<nav><a href='/'>Home</a><a href='/a'>About</a></nav>",
        ] {
            assert!(extract(html).is_err());
        }
    }
    #[test]
    fn rejects_block_page() {
        assert!(extract("<html><title>Just a moment...</title><body><h1>Verify you are human</h1><p>Please enable JavaScript and cookies to continue. Checking your browser before accessing the website.</p></body></html>").is_err());
    }
    #[test]
    fn rejects_client_challenge_page_observed_on_mozilla_support() {
        let html = "<html><title>Client Challenge</title><body><main><h1>Client Challenge</h1><p>A required part of this site couldn’t load. This may be due to a browser extension, network issues, or browser settings. Please check your connection, disable any ad blockers, or try using a different browser.</p></main></body></html>";
        assert!(extract_with_media(
            html,
            "https://support.mozilla.org/es/kb/traduccion-pagina-web"
        )
        .is_err());
    }
    #[test]
    fn accepts_article_explaining_a_client_challenge_error() {
        let html = ARTICLE.replace("Water storage", "Diagnosing a Client Challenge error")
            .replace("Local operators", "The message A required part of this site couldn’t load can appear when JavaScript is blocked. Local operators");
        assert!(extract(&html).is_ok());
    }
    #[test]
    fn accepts_article_discussing_captcha() {
        let html = ARTICLE.replace("Water storage", "How CAPTCHA systems work");
        assert!(extract(&html).is_ok());
    }
    #[test]
    fn rejects_long_link_menu() {
        let html = format!(
            "<html><body><div>{}</div></body></html>",
            "<a href='/'>Browse products and latest collections</a>".repeat(30)
        );
        assert!(extract(&html).is_err());
    }
    #[test]
    fn rejects_robots_denial() {
        assert!(extract("<html><title>Request blocked</title><body><p>Your request was blocked by robots.txt. Please contact the site administrator for additional information before requesting this resource again.</p></body></html>").is_err());
    }
    #[test]
    fn accepts_article_about_access_denied() {
        let html = ARTICLE
            .replace("Water storage", "Fixing access denied errors")
            .replace(
                "Local operators",
                "A request blocked by robots.txt can be diagnosed. Local operators",
            );
        assert!(extract(&html).is_ok());
    }
    #[test]
    fn rejects_cloudflare_security_interstitial() {
        let html = "<html><head><title>Attention Required! | Cloudflare</title></head><body><h1>Sorry, you have been blocked</h1><h2>You are unable to access example.com</h2><h2>Why have I been blocked?</h2><p>This website is using a security service to protect itself from online attacks. The action you just performed triggered the security solution. There are several actions that could trigger this block including submitting a certain word or phrase, a SQL command or malformed data.</p><h2>What can I do to resolve this?</h2><p>You can email the site owner to let them know you were blocked. Please include what you were doing when this page came up and the Cloudflare Ray ID found at the bottom of this page.</p></body></html>";
        assert!(extract(html).is_err());
    }
    #[test]
    fn rejects_account_verification_redirect_with_only_cookie_and_error_text() {
        let html = "<html><title>Mercado Libre México</title><body><main><h1>Mercado Libre</h1><p>Usamos cookies para mejorar tu experiencia en Mercado Libre. Consulta más información en nuestro Centro de Privacidad. Puedes aceptar o configurar tus preferencias.</p><p>Guardamos tus preferencias. Algo salió mal. Por favor vuelve a intentarlo.</p></main></body></html>";
        assert!(extract_with_media(
            html,
            "https://www.mercadolibre.com.mx/gz/account-verification?go=https%3A%2F%2Fwww.mercadolibre.com.mx%2Fproduct"
        ).is_err());
    }
    #[test]
    fn rejects_dynamic_catalog_with_only_newsletter_filters_and_loading_text() {
        // Minimized from the public HTML captured on 2026-10-06. The catalogue
        // contains no product rows until JavaScript loads them; newsletter text
        // must not make this page count as successfully downloaded evidence.
        let html = r#"<html><title>Marcas de Lavadoras · Comprar ELECTRODOMÉSTICOS BARATOS</title><body>
            <section class="ecode_newsletter_content"><div class="ecode_newsletter_info">
                <h3>Suscríbete a nuestra <span>Newsletter</span></h3><p>Entérate de todas nuestras noticias, ofertas y promociones y recibe un cupón de 5 € de descuento para tu primera compra (importe mínimo de la compra 50 €).</p>
            </div><form><input type="email" placeholder="Escribe aquí tu email"/><input type="submit" value="Enviar"/></form></section>
            <section class="ecode_searcher_results"><section class="ecode_filters_list"><p>Filtros</p><div class="ecode_filters"><p>Marcas</p><p>Categorías</p><p>Disponibilidad</p><p>Precio</p></div></section>
            <section class="ecode_searcher_results_products"><div class="ecode_searcher_toolbar"><p id="ecode_searcher_total"></p><button type="button">Filtros</button></div>
                <div aria-live="polite" class="ecode_searcher_loading"><span aria-hidden="true" class="ecode_searcher_loading_spin"></span>Buscando productos…</div>
                <div id="ecode_searcher_featured"></div><section class="ecode_searcher_products" id="ecode_searcher_products"></section><div id="ecode_searcher_pagination"></div>
            </section></section></body></html>"#;
        assert!(extract_with_media(
            html,
            "https://www.lacasadelelectrodomestico.com/Seccion~x~Lavadoras-por-marcas~IDSeccion~554.html"
        ).is_err());
    }
    #[test]
    fn accepts_article_about_cookie_preferences_and_catalog_loading() {
        let html = "<html><title>Cómo diagnosticar la carga de un catálogo</title><body><article><h1>Cookies y catálogos dinámicos</h1><p>Un catálogo que muestra Buscando productos puede tener un error en su API. Revisa la respuesta del servidor y comprueba que incluye los productos solicitados antes de actualizar los filtros de la página.</p><p>Un formulario de newsletter y el aviso Usamos cookies para mejorar tu experiencia son componentes separados. Guardamos tus preferencias no confirma que la lista de productos haya cargado. Comprueba cada componente por separado.</p></article></body></html>";
        assert!(extract_with_media(html, "https://example.com/docs/account-verification").is_ok());
    }
    #[test]
    fn accepts_short_product_description_with_real_specifications_and_ratings() {
        let html = "<html><title>Lavadora frontal de 10 kg</title><body><main><h1>Lavadora frontal de 10 kg</h1><p>Esta lavadora de carga frontal tiene una capacidad de 10 kg, motor inverter y velocidad máxima de centrifugado de 1400 revoluciones por minuto. Incluye ciclos para algodón y prendas delicadas, además de un programa rápido de 30 minutos.</p><p>Los compradores le dan una valoración media de 4.6 sobre 5. La garantía del fabricante cubre un año para piezas y mano de obra. Consulta las condiciones de entrega y las dimensiones del equipo antes de comprar.</p></main></body></html>";
        assert!(
            extract_with_media(html, "https://www.sears.com.mx/producto/lavadora-frontal").is_ok()
        );
    }
    #[test]
    fn preserves_excluded_article_heading() {
        let html = ARTICLE.replace(
            "<h1>Water storage</h1>",
            "<h1>Rainwater engineering guide</h1>",
        );
        assert!(extract(&html)
            .unwrap()
            .starts_with("# Rainwater engineering guide\n\n"));
    }
    #[test]
    fn preserves_metadata_title_without_heading() {
        let html = ARTICLE
            .replace(
                "<html>",
                "<html><head><title>Rainwater engineering guide</title></head>",
            )
            .replace("<h1>Water storage</h1>", "");
        assert!(extract(&html)
            .unwrap()
            .starts_with("# Rainwater engineering guide\n\n"));
    }
    #[test]
    fn prefers_article_heading_over_site_heading() {
        let html = ARTICLE
            .replace("<body>", "<body><header><h1>Site catalog</h1></header>")
            .replace(
                "<h1>Water storage</h1>",
                "<h1>Rainwater engineering guide</h1>",
            );
        assert!(extract(&html)
            .unwrap()
            .starts_with("# Rainwater engineering guide\n\n"));
    }
    #[test]
    fn rejects_oversize() {
        assert!(extract(&"x".repeat(2_000_001)).is_err());
    }
    #[test]
    fn rejects_excessive_elements() {
        assert!(extract(&"<i>x</i>".repeat(50_001)).is_err());
    }
}
