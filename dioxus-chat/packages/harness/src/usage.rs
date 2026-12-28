//! Consumo: cuánto se ha usado cada modelo y cuánto cuesta. Se apunta en el equipo a partir de lo que cada
//! proveedor devuelve con la respuesta; las API de consumo oficiales piden una clave de administrador, y no todos
//! los proveedores tienen una. No se guarda nada del contenido.

use crate::accounts::ProviderKind;
use crate::http;
use crate::provider::{Provider, ProviderError, SearchAnswer, StreamChunk, TurnReply, TurnRequest, Usage};
use async_trait::async_trait;
use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Chat,
    Agent,
}

/// Una petición atendida.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Segundos Unix.
    pub at: i64,
    pub provider: ProviderKind,
    pub model: String,
    pub origin: Origin,
    #[serde(flatten)]
    pub usage: Usage,
    /// En dólares, con el precio de ese momento. `None`: precio desconocido.
    #[serde(default)]
    pub cost: Option<f64>,
}

impl UsageRecord {
    pub fn day(&self) -> NaiveDate {
        let at = DateTime::from_timestamp(self.at, 0).unwrap_or_default();
        at.with_timezone(&Local).date_naive()
    }
}

pub type UsageSink = Arc<dyn Fn(UsageRecord) + Send + Sync>;

/// Avisa a `sink` de cada petición que `provider` complete.
pub fn metered(provider: Arc<dyn Provider>, kind: ProviderKind, origin: Origin, sink: UsageSink) -> Arc<dyn Provider> {
    Arc::new(Metered { provider, kind, origin, sink })
}

struct Metered {
    provider: Arc<dyn Provider>,
    kind: ProviderKind,
    origin: Origin,
    sink: UsageSink,
}

impl Metered {
    fn record(&self, usage: Usage) {
        (self.sink)(UsageRecord {
            at: Local::now().timestamp(),
            provider: self.kind,
            model: self.provider.model().into(),
            origin: self.origin,
            usage,
            cost: None,
        });
    }
}

#[async_trait]
impl Provider for Metered {
    fn id(&self) -> &str {
        self.provider.id()
    }
    fn model(&self) -> &str {
        self.provider.model()
    }
    async fn turn(
        &self,
        request: TurnRequest<'_>,
        on_chunk: &(dyn Fn(StreamChunk) + Send + Sync),
    ) -> Result<TurnReply, ProviderError> {
        let reply = self.provider.turn(request, on_chunk).await?;
        self.record(reply.usage);
        Ok(reply)
    }
    fn can_search(&self) -> bool {
        self.provider.can_search()
    }
    async fn search(&self, query: &str) -> Result<SearchAnswer, ProviderError> {
        let answer = self.provider.search(query).await?;
        self.record(answer.usage);
        Ok(answer)
    }
}

/// Registro en disco: un archivo JSONL por mes.
pub struct UsageLog {
    dir: PathBuf,
    writing: Mutex<()>,
}

impl UsageLog {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), writing: Mutex::new(()) }
    }

    pub fn append(&self, record: &UsageRecord) -> Result<(), String> {
        let line = serde_json::to_string(record).map_err(|e| e.to_string())? + "\n";
        let path = self.dir.join(record.day().format("%Y-%m.jsonl").to_string());
        let _writing = self.writing.lock().unwrap();
        std::fs::create_dir_all(&self.dir)
            .and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(path))
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| format!("No se pudo guardar el consumo: {e}"))
    }

    /// Peticiones desde `since`, incluido. Salta las líneas dañadas.
    pub fn since(&self, since: NaiveDate) -> Vec<UsageRecord> {
        let first = since.format("%Y-%m.jsonl").to_string();
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().as_ref() >= first.as_str()))
            .collect();
        files.sort();
        files
            .iter()
            .filter_map(|p| std::fs::read(p).ok())
            .flat_map(|raw| {
                String::from_utf8_lossy(&raw).lines().filter_map(|l| serde_json::from_str(l).ok()).collect::<Vec<_>>()
            })
            .filter(|r: &UsageRecord| r.day() >= since)
            .collect()
    }
}

/// Dólares por millón de tokens.
#[derive(Clone, Debug, PartialEq, Deserialize)]
struct Price {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct ModelPrice {
    #[serde(flatten)]
    base: Price,
    #[serde(default)]
    tiers: Vec<Tier>,
}

/// Precio de las peticiones cuya entrada pasa de cierto tamaño.
#[derive(Clone, Debug, PartialEq, Deserialize)]
struct Tier {
    tier: TierLimit,
    #[serde(flatten)]
    price: Price,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
struct TierLimit {
    size: u64,
}

const PRICES_URL: &str = "https://models.dev/api.json";
const PRICED: [(ProviderKind, &str); 4] = [
    (ProviderKind::Claude, "anthropic"),
    (ProviderKind::OpenAi, "openai"),
    (ProviderKind::Gemini, "google"),
    (ProviderKind::NearAi, "nearai"),
];
/// Claude y OpenAI cobran 10 USD por cada mil búsquedas, además de los tokens.
const SEARCH_PRICE: f64 = 0.01;

/// Tarifas públicas, recopiladas por models.dev (licencia MIT).
#[derive(Clone, Debug, Default)]
pub struct PriceList(HashMap<(&'static str, String), ModelPrice>);

impl PriceList {
    /// Las que vienen con la app, para cuando no hay conexión.
    pub fn bundled() -> Self {
        Self::parse(include_str!("prices.json")).expect("prices.json")
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let list: Value = serde_json::from_str(raw).map_err(|e| format!("Lista de precios no reconocida: {e}"))?;
        let mut prices = HashMap::new();
        for (_, id) in PRICED {
            let before = prices.len();
            for (model, info) in list[id]["models"].as_object().into_iter().flatten() {
                if let Ok(price) = serde_json::from_value::<ModelPrice>(info["cost"].clone()) {
                    prices.insert((id, model.clone()), price);
                }
            }
            if prices.len() == before {
                return Err(format!("La lista de precios no incluye {id}"));
            }
        }
        Ok(Self(prices))
    }

    /// Descarga las tarifas actuales, reducidas a lo que usa [`PriceList::parse`]. No envía nada del usuario.
    pub async fn download() -> Result<String, String> {
        let request = http::client().get(PRICES_URL).timeout(Duration::from_secs(60));
        let response = http::send(request).await.map_err(|e| e.to_string())?;
        let mut list = http::json(response).await.map_err(|e| e.to_string())?;
        let mut kept = Map::new();
        for (_, id) in PRICED {
            let mut models = Map::new();
            if let Some(all) = list[id]["models"].as_object_mut() {
                for (name, info) in all.iter_mut().filter(|(_, info)| info["cost"].is_object()) {
                    models.insert(name.clone(), json!({ "cost": info["cost"].take() }));
                }
            }
            kept.insert(id.into(), json!({ "models": models }));
        }
        let raw = Value::Object(kept).to_string();
        Self::parse(&raw).map(|_| raw)
    }

    /// Coste en dólares, o `None` si no se conoce el precio o el servidor no dijo cuánto se usó.
    pub fn cost(&self, kind: ProviderKind, model: &str, usage: &Usage) -> Option<f64> {
        if usage.reported_cost.is_some() {
            return usage.reported_cost;
        }
        let prompt = usage.prompt_tokens();
        if prompt + usage.output_tokens == 0 {
            return None;
        }
        let model = self.find(kind, model)?;
        let tier = model.tiers.iter().filter(|t| prompt > t.tier.size).max_by_key(|t| t.tier.size);
        let price = tier.map_or(&model.base, |t| &t.price);
        let tokens = usage.input_tokens as f64 * price.input
            + usage.cached_input_tokens as f64 * price.cache_read.unwrap_or(price.input)
            + usage.cache_write_tokens as f64 * price.cache_write.unwrap_or(price.input)
            + usage.output_tokens as f64 * price.output;
        let searches = match kind {
            ProviderKind::Claude | ProviderKind::OpenAi => usage.searches as f64 * SEARCH_PRICE,
            // Gemini incluye miles de búsquedas gratis al mes: no se sabe cuáles se cobran.
            _ => 0.0,
        };
        Some(tokens / 1_000_000.0 + searches)
    }

    fn find(&self, kind: ProviderKind, model: &str) -> Option<&ModelPrice> {
        let id = PRICED.iter().find(|(k, _)| *k == kind)?.1;
        let get = |m: &str| self.0.get(&(id, m.to_string()));
        get(model).or_else(|| get(undated(model)?))
    }
}

/// Nombre sin la fecha de la versión: `x-20251001` o `x-2025-10-01`.
fn undated(model: &str) -> Option<&str> {
    ["-00000000", "-0000-00-00"].into_iter().find_map(|shape| {
        let (name, date) = model.split_at_checked(model.len().checked_sub(shape.len())?)?;
        let fits = date.chars().zip(shape.chars()).all(|(c, s)| if s == '0' { c.is_ascii_digit() } else { c == s });
        (fits && !name.is_empty()).then_some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::tests::TempDir;

    fn usage(input: u64, cached: u64, written: u64, output: u64) -> Usage {
        Usage {
            input_tokens: input,
            cached_input_tokens: cached,
            cache_write_tokens: written,
            output_tokens: output,
            ..Default::default()
        }
    }

    fn close(cost: Option<f64>, expected: f64) {
        assert!((cost.unwrap() - expected).abs() < 1e-9, "{cost:?} != {expected}");
    }

    #[test]
    fn prices_every_kind_of_token() {
        let raw = r#"{"anthropic":{"models":{"m":{"cost":{"input":4,"output":20,"cache_read":0.2,"cache_write":5,
            "tiers":[{"input":8,"output":40,"tier":{"type":"context","size":1000000}}]}}}},
            "openai":{"models":{"m":{"cost":{"input":1,"output":2}}}},
            "google":{"models":{"m":{"cost":{"input":1,"output":2}}}},
            "nearai":{"models":{"m":{"cost":{"input":1,"output":2}}}}}"#;
        let list = PriceList::parse(raw).unwrap();
        let claude = ProviderKind::Claude;
        close(list.cost(claude, "m", &usage(10_000, 40_000, 2_000, 15_000)), 0.04 + 0.008 + 0.01 + 0.3);
        // Por encima del límite toda la petición va al otro precio.
        close(list.cost(claude, "m", &usage(1_000_000, 1, 0, 0)), 8.000008);
        close(list.cost(claude, "m-20260101", &Usage { searches: 2, ..usage(1_000_000, 0, 0, 0) }), 4.02);
        close(list.cost(ProviderKind::Gemini, "m", &Usage { searches: 2, ..usage(1_000_000, 0, 0, 0) }), 1.0);
        assert_eq!(list.cost(claude, "otro", &usage(1, 0, 0, 1)), None);
        assert_eq!(list.cost(claude, "m", &Usage::default()), None);
        let reported = Usage { reported_cost: Some(0.5), ..usage(1, 0, 0, 1) };
        assert_eq!(list.cost(ProviderKind::Compatible, "x", &reported), Some(0.5));
        assert!(PriceList::parse(r#"{"anthropic":{"models":{}}}"#).is_err());
    }

    #[test]
    fn bundled_prices_cover_the_default_model() {
        let list = PriceList::bundled();
        close(list.cost(ProviderKind::Claude, crate::claude::DEFAULT_MODEL, &usage(1_000_000, 0, 0, 1_000_000)), 24.0);
    }

    #[tokio::test]
    #[ignore = "usa la red"]
    async fn downloads_current_prices() {
        let raw = PriceList::download().await.unwrap();
        let list = PriceList::parse(&raw).unwrap();
        assert!(raw.len() < 200_000, "{}", raw.len());
        assert!(list.cost(ProviderKind::Claude, crate::claude::DEFAULT_MODEL, &usage(1, 0, 0, 1)).is_some());
    }

    #[test]
    fn dates_are_dropped_from_names() {
        assert_eq!(undated("claude-haiku-4-5-20251001"), Some("claude-haiku-4-5"));
        assert_eq!(undated("gpt-4o-2024-08-06"), Some("gpt-4o"));
        for same in ["claude-opus-5-6", "gpt-5", "modelo", "20251001", ""] {
            assert_eq!(undated(same), None, "{same}");
        }
    }

    #[test]
    fn log_survives_a_damaged_line() {
        let dir = TempDir::new();
        let log = UsageLog::new(dir.0.join("uso"));
        let record = |at: i64| UsageRecord {
            at,
            provider: ProviderKind::Gemini,
            model: "m".into(),
            origin: Origin::Chat,
            usage: usage(1, 2, 3, 4),
            cost: Some(0.1),
        };
        let now = Local::now().timestamp();
        let old = record(now - 200 * 86_400);
        log.append(&old).unwrap();
        log.append(&record(now)).unwrap();
        let file = dir.0.join("uso").join(old.day().format("%Y-%m.jsonl").to_string());
        std::fs::OpenOptions::new().append(true).open(file).unwrap().write_all(b"{\"at\":\n").unwrap();
        assert_eq!(log.since(record(now).day()), [record(now)]);
        assert_eq!(log.since(old.day()).len(), 2);
    }
}
