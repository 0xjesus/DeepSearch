use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

pub fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var("HOME").context("HOME is not configured")?,
    ))
}
pub fn default_config_dir() -> Result<PathBuf> {
    Ok(home()?.join(".config/deepsearch"))
}
pub fn default_state_dir() -> Result<PathBuf> {
    Ok(home()?.join(".local/state/deepsearch"))
}
pub fn read_env(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in fs::read_to_string(path).unwrap_or_default().lines() {
        let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        if line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            let value = value.trim();
            let value = if (value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\''))
            {
                value.get(1..value.len().saturating_sub(1)).unwrap_or("")
            } else {
                value.split(" #").next().unwrap_or("").trim()
            };
            out.insert(name.trim().to_owned(), value.to_owned());
        }
    }
    out
}
fn string<'a>(value: &'a Value, key: &str, default: &'a str) -> &'a str {
    value[key].as_str().unwrap_or(default)
}
pub fn load_engine(dir: &Path) -> Result<Value> {
    let raw: Value = serde_json::from_slice(
        &fs::read(dir.join("config.json")).context("cannot read engine config")?,
    )
    .context("invalid engine JSON")?;
    if !raw.is_object() {
        bail!("config must be an object");
    }
    for key in [
        "telegram",
        "listen",
        "monthly_limits",
        "thresholds",
        "research",
    ] {
        if !raw[key].is_null() && !raw[key].is_object() {
            bail!("{key} must be an object");
        }
    }
    // Paid APIs and models were removed. A leftover opt-in must fail loudly
    // instead of silently suggesting that something paid is still active.
    for key in ["allow_paid_apis", "allow_paid_llm"] {
        match raw.get(key) {
            None | Some(Value::Bool(false)) => {}
            Some(_) => bail!("{key} ya no existe: DeepSearch solo usa servicios gratuitos; elimina la opción o déjala en false"),
        }
    }
    let token = raw["token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("engine token is required")?;
    let env = read_env(&dir.join("providers.env"));
    let mut providers = json!({});
    for (name, key) in [
        ("searxng", ""),
        ("searxtor", ""),
        ("freeserp", ""),
        ("github", "GITHUB_TOKEN"),
        ("mwmbl", ""),
        ("wiby", ""),
    ] {
        providers[name] = json!({"key":env.get(key).filter(|v|!v.is_empty()),"monthly_limit":raw["monthly_limits"][name]});
    }
    let public_sources = raw.get("public_sources");
    if let Some(selected) = public_sources {
        if !selected.as_array().is_some_and(|names| {
            names.iter().all(|n| {
                n.as_str()
                    .is_some_and(|n| crate::providers::public_sources::NAMES.contains(&n))
            })
        }) {
            bail!("public_sources must be an array of supported public catalog names");
        }
    }
    for name in crate::providers::public_sources::NAMES {
        let enabled =
            public_sources.is_none_or(|names| names.as_array().unwrap().iter().any(|n| n == name));
        providers[name] = json!({"monthly_limit":raw["monthly_limits"][name],"enabled":enabled});
    }
    providers["searxng"]["url"] = json!(string(&raw, "searxng_url", "http://127.0.0.1:8888"));
    providers["searxtor"]["url"] = providers["searxng"]["url"].clone();
    let tg = &raw["telegram"];
    let enabled = tg.get("enabled").cloned().unwrap_or(json!(false));
    if !enabled.is_boolean() {
        bail!("telegram.enabled must be boolean");
    }
    if enabled == true && tg["botToken"].as_str().filter(|s| !s.is_empty()).is_none() {
        bail!("enabled Telegram requires botToken");
    }
    let chat_ok = tg["chatId"].as_str().is_some_and(|s| !s.is_empty()) || tg["chatId"].is_i64();
    if enabled == true && !chat_ok {
        bail!("enabled Telegram requires chatId");
    }
    let port = raw["listen"].get("port").cloned().unwrap_or(json!(7295));
    if !port.as_u64().is_some_and(|n| n > 0 && n <= 65535) {
        bail!("invalid listen port");
    }
    let r = &raw["research"];
    let max_active = r["max_active_jobs"].as_u64().unwrap_or(1).clamp(1, 4);
    Ok(
        json!({"token":token,"listen":{"host":string(&raw["listen"],"host","127.0.0.1"),"port":port},
        "telegram":{"enabled":enabled,"chatId":tg["chatId"],"botToken":tg["botToken"]},
        "providers":providers,"thresholds":{"warn":raw["thresholds"]["warn"].as_f64().unwrap_or(0.8),"urgent":raw["thresholds"]["urgent"].as_f64().unwrap_or(0.95)},
        "research":{"max_active_jobs":max_active,
            "sources_per_query":r["sources_per_query"].as_u64().unwrap_or(8).clamp(1,30),"download_slots":r["download_slots"].as_u64().unwrap_or(4).clamp(1,12),
            "max_sources":r["max_sources"].as_u64().unwrap_or(150).clamp(10,500)}}),
    )
}
pub fn load_client(dir: &Path) -> Result<Value> {
    let token = fs::read_to_string(dir.join("token")).context("cannot read MCP token")?;
    if token.trim().is_empty() {
        bail!("MCP token is empty");
    }
    // One engine per line: the primary first, then replicas to fail over to.
    let hosts = fs::read_to_string(dir.join("engine-host"))
        .unwrap_or_else(|_| "127.0.0.1".into());
    let mut bases = Vec::new();
    for host in hosts.lines().map(str::trim) {
        if host.is_empty() || host.starts_with('#') {
            continue;
        }
        let base = if host.starts_with("http://") || host.starts_with("https://") {
            host.to_string()
        } else {
            format!("http://{host}:7295")
        };
        let u = url::Url::parse(&base).context("invalid engine URL")?;
        if !["http", "https"].contains(&u.scheme()) || u.host_str().is_none() {
            bail!("invalid engine scheme");
        }
        bases.push(base.trim_end_matches('/').to_string());
    }
    if bases.is_empty() {
        bases.push("http://127.0.0.1:7295".into());
    }
    let primary = url::Url::parse(&bases[0]).context("invalid engine URL")?;
    let env = read_env(&dir.join("providers.env"));
    Ok(
        json!({"base_url":bases[0],"base_urls":bases,"token":token.trim(),"searxng_url":env.get("SEARXNG_URL").cloned().unwrap_or_else(||format!("http://{}:8888",primary.host_str().unwrap_or("127.0.0.1")))}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn telegram_alerts_need_bot_token_and_chat_id() {
        let d = tempfile::tempdir().unwrap();
        let config = d.path().join("config.json");
        fs::write(&config, r#"{"token":"secret","telegram":{"enabled":true,"botToken":"1:a","chatId":"42"}}"#).unwrap();
        let v = load_engine(d.path()).unwrap();
        assert_eq!(v["telegram"]["chatId"], "42");
        fs::write(&config, r#"{"token":"secret"}"#).unwrap();
        assert_eq!(load_engine(d.path()).unwrap()["telegram"]["enabled"], false);
        for bad in [
            r#"{"token":"secret","telegram":{"enabled":true,"chatId":"42"}}"#,
            r#"{"token":"secret","telegram":{"enabled":true,"botToken":"1:a"}}"#,
            r#"{"token":"secret","telegram":{"enabled":"yes","botToken":"1:a","chatId":"42"}}"#,
        ] {
            fs::write(&config, bad).unwrap();
            assert!(load_engine(d.path()).is_err(), "{bad}");
        }
    }
    #[test]
    fn leftover_paid_opt_ins_are_rejected_and_false_is_tolerated() {
        let d = tempfile::tempdir().unwrap();
        let config = d.path().join("config.json");
        for ok in [
            r#"{"token":"secret"}"#,
            r#"{"token":"secret","allow_paid_apis":false,"allow_paid_llm":false}"#,
        ] {
            fs::write(&config, ok).unwrap();
            let v = load_engine(d.path()).unwrap();
            assert!(v.get("allow_paid_apis").is_none(), "{ok}");
            assert!(v.get("allow_paid_llm").is_none(), "{ok}");
        }
        for bad in [
            r#"{"token":"secret","allow_paid_apis":true}"#,
            r#"{"token":"secret","allow_paid_llm":true}"#,
            r#"{"token":"secret","allow_paid_llm":"false"}"#,
        ] {
            fs::write(&config, bad).unwrap();
            assert!(load_engine(d.path()).is_err(), "{bad}");
        }
    }
    #[test]
    fn paid_keys_and_model_settings_are_never_loaded() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join("providers.env"),
            "BRAVE_API_KEY=b\nEXA_API_KEY=e\nTAVILY_API_KEY=t\nOPENAI_API_KEY=o\nOPENROUTER_API_KEY=r\n",
        )
        .unwrap();
        fs::write(
            d.path().join("config.json"),
            r#"{"token":"secret","research":{"openai_url":"https://openrouter.ai/api/v1","openai_key_env":"OPENROUTER_API_KEY","opencode_enabled":true,"subscription_enabled":true,"local_url":"http://127.0.0.1:8082"}}"#,
        )
        .unwrap();
        let v = load_engine(d.path()).unwrap();
        let text = v.to_string();
        for leaked in ["\"b\"", "\"e\"", "\"t\"", "\"o\"", "\"r\"", "openrouter", "opencode", "subscription", "local_url"] {
            assert!(!text.contains(leaked), "{leaked}: {text}");
        }
        for retired in ["brave", "exa", "tavily"] {
            assert!(v["providers"].get(retired).is_none());
        }
        fs::write(d.path().join("token"), "token\n").unwrap();
        fs::write(d.path().join("allow-paid-apis"), "true\n").unwrap();
        let c = load_client(d.path()).unwrap();
        assert!(c.get("brave_key").is_none());
        assert!(c.get("allow_paid_apis").is_none());
    }
    #[test]
    fn env_quoted_values_and_dns_defaults() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("token"), "token\n").unwrap();
        fs::write(
            d.path().join("providers.env"),
            "export GITHUB_TOKEN='test-key'\nSEARXNG_URL=http://sx:8888 # hello\n",
        )
        .unwrap();
        let v = load_client(d.path()).unwrap();
        assert_eq!(v["base_url"], "http://127.0.0.1:7295");
        assert_eq!(v["searxng_url"], "http://sx:8888");
        assert_eq!(read_env(&d.path().join("providers.env"))["GITHUB_TOKEN"], "test-key");
        assert_eq!(v["base_urls"], json!(["http://127.0.0.1:7295"]));
        fs::write(
            d.path().join("engine-host"),
            "motor.example.ts.net\n# replica\n\nreplica.example.ts.net\n",
        )
        .unwrap();
        let v = load_client(d.path()).unwrap();
        assert_eq!(v["base_url"], "http://motor.example.ts.net:7295");
        assert_eq!(
            v["base_urls"],
            json!(["http://motor.example.ts.net:7295", "http://replica.example.ts.net:7295"])
        );
        assert_eq!(v["searxng_url"], "http://sx:8888");
    }
    #[test]
    fn catalogs_are_free_by_default_and_can_be_explicitly_disabled() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("config.json"), r#"{"token":"fixture"}"#).unwrap();
        let c = load_engine(d.path()).unwrap();
        assert!(crate::providers::public_sources::NAMES
            .iter()
            .all(|n| c["providers"][n]["enabled"] == true));
        fs::write(
            d.path().join("config.json"),
            r#"{"token":"fixture","public_sources":["crossref"]}"#,
        )
        .unwrap();
        let c = load_engine(d.path()).unwrap();
        assert_eq!(c["providers"]["crossref"]["enabled"], true);
        assert_eq!(c["providers"]["europepmc"]["enabled"], false);
        fs::write(
            d.path().join("config.json"),
            r#"{"token":"fixture","public_sources":["unknown"]}"#,
        )
        .unwrap();
        assert!(load_engine(d.path()).is_err());
    }
    #[test]
    fn research_breadth_has_defaults_and_bounds() {
        let d = tempfile::tempdir().unwrap();
        let load = |research: Value| {
            fs::write(
                d.path().join("config.json"),
                json!({"token":"fixture","research":research}).to_string(),
            )
            .unwrap();
            load_engine(d.path()).unwrap()["research"].clone()
        };
        let r = load(json!({}));
        assert_eq!(r["sources_per_query"], 8);
        assert_eq!(r["download_slots"], 4);
        assert_eq!(r["max_sources"], 150);
        let r = load(json!({"sources_per_query":99,"download_slots":0,"max_sources":5000}));
        assert_eq!(r["sources_per_query"], 30);
        assert_eq!(r["download_slots"], 1);
        assert_eq!(r["max_sources"], 500);
    }
}
