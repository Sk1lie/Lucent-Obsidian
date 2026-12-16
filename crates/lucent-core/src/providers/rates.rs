//! Currency rates for the search's « 100 usd to eur » (Frankfurter: the European Central Bank's daily reference
//! rates, free, no account, no key). Asked only when a typed query names two currencies; the request carries nothing
//! but the base currency.

use std::collections::HashMap;
use std::time::Duration;

/// Units of each currency for 1 EUR (EUR itself included).
pub async fn fetch() -> Result<HashMap<String, f64>, String> {
    let res = super::api_poller::CLIENT
        .get("https://api.frankfurter.dev/v1/latest?base=EUR")
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = res.error_for_status().map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    let mut out: HashMap<String, f64> = v
        .get("rates")
        .and_then(|r| r.as_object())
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.to_ascii_uppercase(), v.as_f64()?))).collect())
        .unwrap_or_default();
    if out.is_empty() {
        return Err("no rates".into());
    }
    out.insert("EUR".into(), 1.0);
    Ok(out)
}
