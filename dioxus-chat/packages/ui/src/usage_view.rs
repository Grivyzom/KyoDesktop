//! Consumo de los modelos usados con API key: registro, precios y panel de Configuración.

use crate::ai_providers::describe_provider;
use crate::settings::{get_kyo_data_dir, write_json_atomic};
use chrono::{Days, Local, NaiveDate, Timelike};
use dioxus::prelude::*;
use kyo_harness::usage::{metered, Origin, PriceList, UsageLog, UsageRecord, UsageSink};
use kyo_harness::{Provider, ProviderAccount, ProviderKind};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

static LOG: LazyLock<Option<UsageLog>> = LazyLock::new(|| Some(UsageLog::new(get_kyo_data_dir()?.join("usage"))));

static PRICES: LazyLock<RwLock<PriceList>> = LazyLock::new(|| {
    let saved = prices_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|raw| PriceList::parse(&raw).ok());
    RwLock::new(saved.unwrap_or_else(PriceList::bundled))
});

const PRICES_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

fn prices_path() -> Option<PathBuf> {
    Some(get_kyo_data_dir()?.join("model_prices.json"))
}

/// Conecta con el modelo y apunta el consumo de cada petición.
pub fn connect(account: &ProviderAccount, model: &str, origin: Origin) -> Result<Arc<dyn Provider>, String> {
    let provider = account.connect(model).map_err(|e| describe_provider(&e))?;
    tokio::spawn(refresh_prices());
    let sink: UsageSink = Arc::new(|mut record| {
        record.cost = PRICES.read().unwrap().cost(record.provider, &record.model, &record.usage);
        if let Some(Err(e)) = LOG.as_ref().map(|log| log.append(&record)) {
            eprintln!("[consumo] {e}");
        }
    });
    Ok(metered(provider, account.kind, origin, sink))
}

/// Actualiza las tarifas si tienen más de un día. Sin conexión se siguen usando las que haya.
async fn refresh_prices() {
    let Some(path) = prices_path() else { return };
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_some_and(|age| age < PRICES_MAX_AGE) {
        return;
    }
    let Ok(raw) = PriceList::download().await else { return };
    let Ok(prices) = PriceList::parse(&raw) else { return };
    *PRICES.write().unwrap() = prices;
    let _ = write_json_atomic(&path, &raw);
}

#[derive(Clone, Copy, PartialEq)]
enum Metric {
    Cost,
    Tokens,
}

const PERIODS: [(u64, &str); 4] = [(1, "Hoy"), (7, "7 días"), (30, "30 días"), (90, "90 días")];
const METRICS: [(Metric, &str); 2] = [(Metric::Cost, "Coste"), (Metric::Tokens, "Tokens")];
const PROVIDERS: usize = ProviderKind::ALL.len();

/// Uso acumulado de un modelo, de un tramo o de todo el periodo.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Total {
    requests: u64,
    prompt: u64,
    cached: u64,
    output: u64,
    cost: f64,
    /// Peticiones sin precio conocido.
    unpriced: u64,
}

impl Total {
    fn add(&mut self, r: &UsageRecord) {
        self.requests += 1;
        self.prompt += r.usage.prompt_tokens();
        self.cached += r.usage.cached_input_tokens;
        self.output += r.usage.output_tokens;
        match r.cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced += 1,
        }
    }

    fn value(&self, metric: Metric) -> f64 {
        match metric {
            Metric::Cost => self.cost,
            Metric::Tokens => (self.prompt + self.output) as f64,
        }
    }

    fn cost_text(&self) -> String {
        if self.requests > 0 && self.unpriced == self.requests { "—".into() } else { money(self.cost) }
    }
}

struct Bucket {
    label: String,
    /// En el orden de [`ProviderKind::ALL`].
    providers: [Total; PROVIDERS],
}

struct Report {
    total: Total,
    buckets: Vec<Bucket>,
    /// De más a menos coste.
    models: Vec<(ProviderKind, String, Total)>,
}

/// Agrupa por horas si es un solo día, y si no por días.
fn report(records: &[UsageRecord], today: NaiveDate, days: u64) -> Report {
    let first = today - Days::new(days - 1);
    let hourly = days == 1;
    let labels: Vec<String> = if hourly {
        (0..24).map(|h| format!("{h:02}:00")).collect()
    } else {
        first.iter_days().take(days as usize).map(|d| d.format("%d/%m").to_string()).collect()
    };
    let mut buckets: Vec<Bucket> =
        labels.into_iter().map(|label| Bucket { label, providers: Default::default() }).collect();
    let mut total = Total::default();
    let mut models: BTreeMap<(usize, &str), Total> = BTreeMap::new();
    for r in records {
        let slot = if hourly && r.day() == today {
            hour(r.at)
        } else if hourly {
            continue;
        } else {
            (r.day() - first).num_days() as usize
        };
        let Some(bucket) = buckets.get_mut(slot) else { continue };
        let provider = ProviderKind::ALL.iter().position(|k| *k == r.provider).unwrap_or(0);
        bucket.providers[provider].add(r);
        models.entry((provider, &r.model)).or_default().add(r);
        total.add(r);
    }
    let mut models: Vec<_> =
        models.into_iter().map(|((p, model), t)| (ProviderKind::ALL[p], model.to_string(), t)).collect();
    models.sort_by(|(_, _, a), (_, _, b)| {
        b.cost.total_cmp(&a.cost).then(b.value(Metric::Tokens).total_cmp(&a.value(Metric::Tokens)))
    });
    Report { total, buckets, models }
}

fn hour(at: i64) -> usize {
    chrono::DateTime::from_timestamp(at, 0).unwrap_or_default().with_timezone(&Local).hour() as usize
}

/// Redondea hacia arriba a 1, 2 o 5 × 10ⁿ para el tope del eje.
fn nice_max(value: f64) -> f64 {
    if value <= 0.0 {
        return 1.0;
    }
    let base = 10f64.powf(value.log10().floor());
    [1.0, 2.0, 5.0, 10.0].into_iter().map(|m| m * base).find(|m| *m >= value * 0.999_999).unwrap_or(base * 10.0)
}

fn money(value: f64) -> String {
    let text = match value {
        v if v <= 0.0 => "0".into(),
        v if v < 0.0001 => "< 0.0001".into(),
        v if v < 1.0 => format!("{v:.4}"),
        v => format!("{v:.2}"),
    };
    text.replace('.', ",") + " US$"
}

fn compact(value: f64) -> String {
    let (value, unit) = match value {
        v if v >= 999_950.0 => (v / 1_000_000.0, " M"),
        v if v >= 1_000.0 => (v / 1_000.0, " mil"),
        v => (v, ""),
    };
    let text = format!("{value:.1}");
    text.strip_suffix(".0").unwrap_or(&text).replace('.', ",") + unit
}

fn show(value: f64, metric: Metric) -> String {
    match metric {
        Metric::Cost => money(value),
        Metric::Tokens => compact(value),
    }
}

/// Marca del eje: el coste sin ceros sobrantes.
fn tick(value: f64, metric: Metric) -> String {
    match metric {
        Metric::Cost => format!("{}", (value * 1e8).round() / 1e8).replace('.', ","),
        Metric::Tokens => compact(value),
    }
}

/// Página de consumo oficial del proveedor.
fn usage_page(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Claude => Some("https://platform.claude.com/spending/cost"),
        ProviderKind::OpenAi => Some("https://platform.openai.com/usage"),
        ProviderKind::Gemini => Some("https://aistudio.google.com/usage"),
        ProviderKind::NearAi => Some("https://cloud.near.ai/dashboard/organizations"),
        ProviderKind::Compatible => None,
    }
}

#[component]
pub fn UsagePanel() -> Element {
    let mut days = use_signal(|| 30u64);
    let mut origin = use_signal(|| None::<Origin>);
    let mut metric = use_signal(|| Metric::Cost);
    let records = use_resource(move || {
        let days = days();
        async move {
            refresh_prices().await;
            let read = move || {
                let today = Local::now().date_naive();
                let mut records = LOG.as_ref().map(|log| log.since(today - Days::new(days - 1))).unwrap_or_default();
                let prices = PRICES.read().unwrap();
                for r in records.iter_mut().filter(|r| r.cost.is_none()) {
                    r.cost = prices.cost(r.provider, &r.model, &r.usage);
                }
                (records, today, days)
            };
            tokio::task::spawn_blocking(read).await.unwrap_or_else(|_| (Vec::new(), Local::now().date_naive(), days))
        }
    });
    let report = use_memo(move || {
        let read = records.read();
        let (records, today, days) = read.as_ref()?;
        let wanted: Vec<UsageRecord> =
            records.iter().filter(|r| origin().is_none_or(|o| o == r.origin)).cloned().collect();
        Some(Arc::new(ReportData(report(&wanted, *today, *days))))
    });

    rsx! {
        div { class: "us-panel",
            div { class: "us-head",
                h3 { class: "text-sm font-semibold text-zinc-100", "Consumo de tus API keys" }
                p { class: "dk-muted",
                    "Lo que Kyo ha gastado desde este equipo en Chat y Agente, con cualquier proveedor."
                }
            }
            div { class: "us-filters",
                div { class: "sb-segmented", role: "group", aria_label: "Periodo",
                    for (value, label) in PERIODS {
                        button {
                            key: "{label}",
                            r#type: "button",
                            class: if days() == value { "sb-segment is-selected" } else { "sb-segment" },
                            aria_pressed: if days() == value { "true" } else { "false" },
                            onclick: move |_| days.set(value),
                            "{label}"
                        }
                    }
                }
                select {
                    class: "md-select",
                    aria_label: "Origen",
                    onchange: move |e| origin.set(match e.value().as_str() {
                        "chat" => Some(Origin::Chat),
                        "agent" => Some(Origin::Agent),
                        _ => None,
                    }),
                    option { value: "", "Chat y Agente" }
                    option { value: "chat", "Solo Chat" }
                    option { value: "agent", "Solo Agente" }
                }
            }
            match report() {
                None => rsx! { p { class: "dk-muted", "Leyendo el consumo…" } },
                Some(data) if data.0.total.requests == 0 => rsx! {
                    div { class: "us-empty",
                        strong { "Sin consumo en este periodo" }
                        p { "Aparecerá aquí en cuanto uses un modelo con tu API key. Lo anterior a esta versión no quedó registrado." }
                    }
                },
                Some(data) => rsx! {
                    Summary { total: data.0.total }
                    section { class: "us-card",
                        div { class: "us-card-head",
                            h4 { if metric() == Metric::Cost { "Coste (US$)" } else { "Tokens" } }
                            div { class: "sb-segmented", role: "group", aria_label: "Medida",
                                for (value, label) in METRICS {
                                    button {
                                        key: "{label}",
                                        r#type: "button",
                                        class: if metric() == value { "sb-segment is-selected" } else { "sb-segment" },
                                        aria_pressed: if metric() == value { "true" } else { "false" },
                                        onclick: move |_| metric.set(value),
                                        "{label}"
                                    }
                                }
                            }
                        }
                        Chart { data: data.clone(), metric: metric() }
                    }
                    ModelTable { data }
                },
            }
            footer { class: "us-foot",
                p {
                    "El coste es una estimación con las tarifas públicas de cada modelo, sin impuestos, descuentos ni capas gratuitas. "
                    "No incluye las peticiones canceladas a medias, el cobro por búsqueda de Gemini, ni lo que gastes con la misma clave fuera de Kyo. La cifra que se factura está en la web de cada proveedor:"
                }
                div { class: "us-links",
                    for kind in ProviderKind::ALL {
                        if let Some(url) = usage_page(kind) {
                            button {
                                key: "{kind.id()}",
                                r#type: "button",
                                class: "us-link",
                                onclick: move |_| crate::dashboard::open_in_browser(url),
                                "{kind.label()}"
                            }
                        }
                    }
                }
            }
        }
    }
}

struct ReportData(Report);

impl PartialEq for ReportData {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

#[component]
fn Summary(total: Total) -> Element {
    let cached = share(total.cached, total.prompt);
    let requests = compact(total.requests as f64);
    rsx! {
        dl { class: "us-stats",
            div {
                dt { "Coste estimado" }
                dd { "{total.cost_text()}" }
                if total.unpriced > 0 {
                    span { "{total.unpriced} sin precio conocido" }
                }
            }
            div {
                dt { "Entrada" }
                dd { {compact(total.prompt as f64)} }
                span { "{cached} % de caché" }
            }
            div { dt { "Salida" } dd { {compact(total.output as f64)} } span { "tokens" } }
            div { dt { "Peticiones" } dd { "{requests}" } }
        }
    }
}

fn share(part: u64, whole: u64) -> u64 {
    if whole == 0 { 0 } else { (part as f64 * 100.0 / whole as f64).round() as u64 }
}

#[component]
fn Chart(data: Arc<ReportData>, metric: Metric) -> Element {
    let mut active = use_signal(|| None::<usize>);
    let buckets = &data.0.buckets;
    let sum = |b: &Bucket| b.providers.iter().map(|t| t.value(metric)).sum::<f64>();
    let max = nice_max(buckets.iter().map(sum).fold(0.0, f64::max));
    let used: Vec<usize> =
        (0..PROVIDERS).filter(|p| buckets.iter().any(|b| b.providers[*p].requests > 0)).collect();
    let last = buckets.len() - 1;
    let columns = buckets.iter().enumerate().map(|(i, b)| {
        let segments: Vec<(usize, f64)> = (0..PROVIDERS)
            .map(|p| (p, b.providers[p].value(metric) * 100.0 / max))
            .filter(|(_, height)| *height > 0.0)
            .collect();
        let total = show(sum(b), metric);
        let tabindex = if segments.is_empty() { "-1" } else { "0" };
        rsx! {
            div {
                key: "{b.label}",
                class: if active() == Some(i) { "us-col is-active" } else { "us-col" },
                role: "img",
                tabindex,
                aria_label: "{b.label}: {total}",
                onmouseenter: move |_| active.set(Some(i)),
                onfocus: move |_| active.set(Some(i)),
                onblur: move |_| active.set(None),
                for (p, height) in segments {
                    i { key: "{p}", class: "us-bar us-p{p}", style: "height: {height:.3}%" }
                }
            }
        }
    });
    // Al cambiar de periodo puede quedar señalada una barra que ya no existe.
    let tip = active().filter(|i| *i <= last).map(|i| {
        let left = (i as f64 + 0.5) * 100.0 / buckets.len() as f64;
        let b = &buckets[i];
        let rows: Vec<(usize, String)> = (0..PROVIDERS)
            .filter(|p| b.providers[*p].requests > 0)
            .map(|p| (p, if metric == Metric::Cost { b.providers[p].cost_text() } else { show(b.providers[p].value(metric), metric) }))
            .collect();
        rsx! {
            div { class: "us-tip", style: "left: {left:.2}%; transform: translateX(-{left:.2}%)",
                span { class: "us-tip-title", "{b.label}" }
                if rows.is_empty() { span { "Sin uso" } }
                for (p, value) in rows {
                    span { key: "{p}", class: "us-tip-row",
                        i { class: "us-key us-p{p}" }
                        strong { "{value}" }
                        "{ProviderKind::ALL[p].label()}"
                    }
                }
            }
        }
    });
    rsx! {
        div { class: "us-chart",
            div { class: "us-axis", aria_hidden: "true",
                span { {tick(max, metric)} }
                span { {tick(max / 2.0, metric)} }
                span { "0" }
            }
            div { class: "us-plot", onmouseleave: move |_| active.set(None),
                div { class: "us-cols", {columns} }
                {tip}
            }
            div { class: "us-xaxis", aria_hidden: "true",
                span { "{buckets[0].label}" }
                span { "{buckets[last / 2].label}" }
                span { "{buckets[last].label}" }
            }
        }
        div { class: "us-legend",
            for p in used {
                span { key: "{p}", i { class: "us-dot us-p{p}" } "{ProviderKind::ALL[p].label()}" }
            }
        }
    }
}

#[component]
fn ModelTable(data: Arc<ReportData>) -> Element {
    rsx! {
        section { class: "us-card us-table-card",
            table { class: "kv-table us-table",
                thead {
                    tr {
                        th { scope: "col", "Modelo" }
                        th { scope: "col", "Peticiones" }
                        th { scope: "col", "Entrada" }
                        th { scope: "col", "Salida" }
                        th { scope: "col", "Coste" }
                    }
                }
                tbody {
                    for (kind, model, t) in data.0.models.iter() {
                        tr { key: "{kind.id()}/{model}",
                            td {
                                span { class: "us-model", title: "{model}", "{model}" }
                                small { "{kind.label()}" }
                            }
                            td { "{t.requests}" }
                            td {
                                {compact(t.prompt as f64)}
                                small { {share(t.cached, t.prompt).to_string()} " % caché" }
                            }
                            td { {compact(t.output as f64)} }
                            td { "{t.cost_text()}" }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyo_harness::Usage;

    fn record(at: i64, provider: ProviderKind, model: &str, output: u64, cost: Option<f64>) -> UsageRecord {
        let usage = Usage { input_tokens: 10, cached_input_tokens: 30, output_tokens: output, ..Default::default() };
        UsageRecord { at, provider, model: model.into(), origin: Origin::Chat, usage, cost }
    }

    #[test]
    fn groups_by_day_and_model() {
        let now = Local::now().timestamp();
        let today = record(now, ProviderKind::Claude, "a", 0, None).day();
        let records = [
            record(now, ProviderKind::Claude, "a", 5, Some(0.5)),
            record(now, ProviderKind::Claude, "a", 5, Some(0.25)),
            record(now, ProviderKind::Compatible, "local", 900, None),
            record(now - 3 * 86_400, ProviderKind::OpenAi, "b", 1, Some(2.0)),
            record(now - 40 * 86_400, ProviderKind::OpenAi, "viejo", 1, Some(9.0)),
        ];
        let week = report(&records, today, 7);
        assert_eq!((week.buckets.len(), week.total.requests, week.total.unpriced), (7, 4, 1));
        assert_eq!((week.total.cost, week.total.prompt, week.total.cached), (2.75, 160, 120));
        let names: Vec<&str> = week.models.iter().map(|(_, m, _)| m.as_str()).collect();
        assert_eq!(names, ["b", "a", "local"]);
        assert_eq!(week.models[2].2.cost_text(), "—");
        assert_eq!(week.buckets[6].providers.iter().map(|t| t.requests).sum::<u64>(), 3);

        let day = report(&records, today, 1);
        assert_eq!((day.buckets.len(), day.total.requests), (24, 3));
        assert_eq!(day.buckets[hour(now)].providers.iter().map(|t| t.requests).sum::<u64>(), 3);
    }

    #[test]
    fn formats_figures() {
        let costs = [0.0, 0.00001, 0.0123, 12.345].map(money);
        assert_eq!(costs, ["0 US$", "< 0,0001 US$", "0,0123 US$", "12,35 US$"].map(String::from));
        let tokens = [0.0, 950.0, 1_000.0, 12_340.0, 999_960.0, 2_500_000.0].map(compact);
        assert_eq!(tokens, ["0", "950", "1 mil", "12,3 mil", "1 M", "2,5 M"].map(String::from));
        assert_eq!([0.0, 0.03, 1.0, 1.2, 700.0].map(nice_max), [1.0, 0.05, 1.0, 2.0, 1000.0]);
        assert_eq!(tick(0.05 / 2.0, Metric::Cost), "0,025");
    }
}
