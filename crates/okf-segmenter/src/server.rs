//! Servidor HTTP del segmentador (especificación, §1; arquitectura técnica, §1 y §2;
//! plan 5, SEG3 y SEG6).
//!
//! `POST /v1/segmentations` recibe el ZIP publicado por el conversor. El servidor
//! comprueba el tipo de contenido, reserva un cupo, copia el cuerpo por bloques a un
//! directorio privado de la petición y ejecuta un proceso hijo (`okf-segmenter
//! segment`) que se aísla, admite, segmenta, escribe y verifica. Solo cuando el hijo
//! informa del éxito abre la salida y responde `200 application/zip` con su longitud; el
//! directorio y el cupo se liberan al terminar la descarga.
//!
//! El supervisor limita la subida, el procesamiento y la descarga con plazos propios.
//! Si el cliente se desconecta, vence un plazo o el hijo termina, se descartan el
//! directorio y el cupo. Al apagar se cierra la admisión y se concede un plazo a las
//! peticiones activas. Los registros usan un identificador operativo de petición y no
//! contienen texto, `access`, `document_key` ni identificadores de contenido.
use crate::config::{CHILD_VAR, Caps, PARENT_VAR, Vars};
use crate::isolation::ChildLimits;
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_core::Stream;
use okf_bundle::Limits;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_util::io::ReaderStream;

/// Configuración del servicio, leída y comprobada al arrancar.
#[derive(Clone, Debug)]
pub struct Settings {
    pub addr: String,
    pub work_dir: PathBuf,
    pub caps: Caps,
    pub limits: Limits,
    /// Bytes comprimidos máximos de la entrada.
    pub max_upload: u64,
    /// Peticiones simultáneas por réplica.
    pub slots: usize,
    /// Duración máxima del proceso hijo.
    pub timeout: Duration,
    /// Plazo para recibir el cuerpo completo.
    pub upload_timeout: Duration,
    /// Plazo para entregar la respuesta completa.
    pub download_timeout: Duration,
    /// Plazo de las peticiones activas al apagar.
    pub shutdown_grace: Duration,
    /// Memoria, CPU y tamaño de archivo del hijo.
    pub child: ChildLimits,
    /// Ejecutable del proceso hijo.
    pub exe: PathBuf,
}

const MIB: u64 = 1 << 20;

impl Settings {
    pub fn from_vars(vars: &Vars) -> Result<Self> {
        let timeout = vars.number("OKF_SEG_TIMEOUT_S", 300)?;
        let settings = Settings {
            addr: vars
                .get("OKF_SEG_ADDR")
                .unwrap_or_else(|| "0.0.0.0:8090".into()),
            work_dir: vars
                .get("OKF_SEG_WORK_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("okf-segmenter")),
            caps: Caps::from_lookup(|n| vars.get(n))?,
            limits: Limits {
                entries: vars.number("OKF_SEG_MAX_ZIP_ENTRIES", 20_000)? as usize,
                entry_bytes: vars.number("OKF_SEG_MAX_ZIP_ENTRY_MB", 512)? * MIB,
                total_bytes: vars.number("OKF_SEG_MAX_ZIP_TOTAL_MB", 2048)? * MIB,
            },
            max_upload: vars.number("OKF_SEG_MAX_UPLOAD_MB", 512)? * MIB,
            slots: vars.number("OKF_SEG_SLOTS", 1)? as usize,
            timeout: Duration::from_secs(timeout),
            upload_timeout: Duration::from_secs(vars.number("OKF_SEG_UPLOAD_TIMEOUT_S", 300)?),
            download_timeout: Duration::from_secs(vars.number("OKF_SEG_DOWNLOAD_TIMEOUT_S", 300)?),
            shutdown_grace: Duration::from_secs(vars.number("OKF_SEG_SHUTDOWN_GRACE_S", 30)?),
            child: ChildLimits {
                memory_mb: vars.number("OKF_SEG_MAX_MEMORY_MB", 2048)?,
                cpu_s: vars.number("OKF_SEG_MAX_CPU_S", timeout)?,
                output_mb: vars.number("OKF_SEG_MAX_OUTPUT_MB", 1024)?,
            },
            exe: std::env::current_exe().context("ruta del ejecutable")?,
        };
        anyhow::ensure!(settings.slots >= 1, "OKF_SEG_SLOTS debe ser al menos 1");
        anyhow::ensure!(
            settings.child.memory_mb >= 64 && settings.child.cpu_s >= 1,
            "OKF_SEG_MAX_MEMORY_MB debe ser al menos 64 y OKF_SEG_MAX_CPU_S, al menos 1"
        );
        Ok(settings)
    }
}

struct App {
    settings: Settings,
    slots: Arc<Semaphore>,
    /// Apagado en curso: no se admiten peticiones nuevas.
    draining: Arc<AtomicBool>,
    /// Venció el plazo del apagado: las peticiones activas se cancelan.
    cancel: tokio::sync::watch::Receiver<bool>,
    next_id: AtomicU64,
}

/// Termina cuando se cancelan las peticiones activas; nunca, si nadie puede cancelarlas.
async fn cancelled(mut rx: tokio::sync::watch::Receiver<bool>) {
    if rx.wait_for(|c| *c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Rutas del servicio. Prepara el área temporal: la crea y borra los restos de una
/// ejecución anterior antes de admitir tráfico.
pub fn router(settings: Settings) -> Result<Router> {
    let (_, cancel) = tokio::sync::watch::channel(false);
    router_with(settings, Arc::new(AtomicBool::new(false)), cancel)
}

fn router_with(
    settings: Settings,
    draining: Arc<AtomicBool>,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<Router> {
    std::fs::create_dir_all(&settings.work_dir).with_context(|| {
        format!(
            "no se pudo crear el área temporal {}",
            settings.work_dir.display()
        )
    })?;
    let mut removed = 0;
    for entry in std::fs::read_dir(&settings.work_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("req-") {
            let _ = std::fs::remove_dir_all(entry.path());
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(removed, "restos de una ejecución anterior eliminados");
    }
    let app = Arc::new(App {
        slots: Arc::new(Semaphore::new(settings.slots)),
        settings,
        draining,
        cancel,
        next_id: AtomicU64::new(1),
    });
    Ok(Router::new()
        .route("/health", get(health))
        .route("/v1/segmentations", post(segmentations))
        .layer(DefaultBodyLimit::disable())
        .with_state(app))
}

async fn health(State(app): State<Arc<App>>) -> Response {
    if app.draining.load(Ordering::SeqCst) {
        (StatusCode::SERVICE_UNAVAILABLE, "apagando").into_response()
    } else {
        "ok".into_response()
    }
}

/// Arranca el servicio y lo detiene con SIGINT o SIGTERM.
pub async fn serve(settings: Settings) -> Result<()> {
    let addr = settings.addr.clone();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("no se pudo escuchar en {addr}"))?;
    serve_on(listener, settings, signal()).await
}

/// Atiende `listener` hasta que termina `stop`. Entonces deja de admitir peticiones,
/// espera a las activas durante `shutdown_grace` y, al vencer el plazo, las cancela: sus
/// hijos terminan y sus directorios se borran.
pub async fn serve_on(
    listener: tokio::net::TcpListener,
    settings: Settings,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let caps = settings.caps;
    let grace = settings.shutdown_grace;
    let draining = Arc::new(AtomicBool::new(false));
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let app = router_with(settings, draining.clone(), cancel_rx)?;
    crate::isolation::log_support();
    tracing::info!(
        addr = %listener.local_addr()?,
        parent_max_tokens = caps.parent_max,
        child_max_tokens = caps.child_max,
        "segmentador escuchando"
    );
    println!("escuchando en {}", listener.local_addr()?);
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop.await;
        let _ = tx.send(true);
    });
    let mut on_stop = rx.clone();
    let graceful = async move {
        let _ = on_stop.wait_for(|s| *s).await;
        draining.store(true, Ordering::SeqCst);
        tracing::info!(grace_s = grace.as_secs(), "apagado: se cierra la admisión");
    };
    let mut on_deadline = rx;
    let deadline = async move {
        let _ = on_deadline.wait_for(|s| *s).await;
        tokio::time::sleep(grace).await;
    };
    let server = axum::serve(listener, app).with_graceful_shutdown(graceful);
    let mut server = std::pin::pin!(server.into_future());
    tokio::select! {
        r = &mut server => return Ok(r?),
        _ = deadline => tracing::warn!("apagado: venció el plazo; se cancelan las peticiones activas"),
    }
    // Las peticiones activas responden 503 o cortan su descarga, y sus hijos y
    // directorios se descartan; se les da un momento para hacerlo.
    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut server).await;
    Ok(())
}

async fn signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

#[derive(Serialize)]
struct ApiError {
    code: &'static str,
    message: String,
}

fn error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            code,
            message: message.into(),
        }),
    )
        .into_response()
}

/// Resultado que el proceso hijo escribe en una línea JSON de su salida estándar.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Ok {
        result_id: String,
        parent_count: usize,
        chunk_count: usize,
        segmentation_status: String,
        #[serde(default)]
        format: String,
        #[serde(default)]
        unit_count: usize,
        #[serde(default)]
        notices: BTreeMap<String, usize>,
        #[serde(default)]
        max_rss_kib: u64,
    },
    Refused {
        code: String,
        http: u16,
        message: String,
        #[serde(default)]
        max_rss_kib: u64,
    },
    Failed {
        message: String,
    },
}

/// Ejecuta la segmentación en el proceso hijo y escribe su resultado en la salida
/// estándar. Los topes y límites llegan del supervisor por el entorno; antes de abrir la
/// entrada, el hijo se aísla en el directorio de su petición.
pub fn child(input: &Path, output: &Path) -> Outcome {
    let vars = Vars::default();
    let settings = (|| -> Result<(Caps, Limits, ChildLimits)> {
        Ok((
            Caps::from_lookup(|n| vars.get(n))?,
            Limits {
                entries: vars.number("OKF_SEG_MAX_ZIP_ENTRIES", 20_000)? as usize,
                entry_bytes: vars.number("OKF_SEG_MAX_ZIP_ENTRY_MB", 512)? * MIB,
                total_bytes: vars.number("OKF_SEG_MAX_ZIP_TOTAL_MB", 2048)? * MIB,
            },
            ChildLimits {
                memory_mb: vars.number("OKF_SEG_MAX_MEMORY_MB", 2048)?,
                cpu_s: vars.number("OKF_SEG_MAX_CPU_S", 300)?,
                output_mb: vars.number("OKF_SEG_MAX_OUTPUT_MB", 1024)?,
            },
        ))
    })();
    let (caps, limits, child) = match settings {
        Ok(s) => s,
        Err(e) => {
            return Outcome::Failed {
                message: format!("{e:#}"),
            };
        }
    };
    let request = output.parent().unwrap_or(Path::new("."));
    if let Err(e) = crate::isolation::apply(&child, request) {
        return Outcome::Failed {
            message: format!("aislamiento: {e:#}"),
        };
    }
    match crate::segment(input, output, &caps, limits) {
        Ok(s) => Outcome::Ok {
            result_id: s.result_id,
            parent_count: s.parent_count,
            chunk_count: s.chunk_count,
            segmentation_status: s.segmentation_status.into(),
            format: s.format,
            unit_count: s.unit_count,
            notices: s
                .notices
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            max_rss_kib: crate::isolation::max_rss_kib(),
        },
        Err(crate::Failure::Refused(r)) => Outcome::Refused {
            code: r.code.as_str().into(),
            http: r.code.http_status(),
            message: r.message,
            max_rss_kib: crate::isolation::max_rss_kib(),
        },
        Err(crate::Failure::Internal(e)) => Outcome::Failed {
            message: format!("{e:#}"),
        },
    }
}

/// Cuerpo de la respuesta que mantiene vivos el directorio de la petición y el cupo
/// hasta que termina la transferencia, vence su plazo o se desconecta el cliente.
struct Delivery {
    inner: ReaderStream<tokio::fs::File>,
    /// Directorio y cupo de la petición. Los libera el primero que termina: la descarga,
    /// la desconexión o el vigilante del plazo, que actúa aunque el cliente no lea.
    held: Arc<std::sync::Mutex<Option<Held>>>,
    expired: bool,
    id: u64,
    len: u64,
    sent: u64,
    started: Instant,
}

type Held = (tempfile::TempDir, OwnedSemaphorePermit);

fn release(held: &std::sync::Mutex<Option<Held>>) -> bool {
    held.lock().map(|mut h| h.take().is_some()).unwrap_or(false)
}

impl Stream for Delivery {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if self.expired {
            return Poll::Ready(None);
        }
        if self.held.lock().map(|h| h.is_none()).unwrap_or(true) {
            self.expired = true;
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "venció el plazo de la descarga",
            ))));
        }
        let next = Pin::new(&mut self.inner).poll_next(cx);
        if let Poll::Ready(Some(Ok(chunk))) = &next {
            let n = chunk.len() as u64;
            self.sent += n;
        }
        next
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        release(&self.held);
        tracing::info!(
            request = self.id,
            bytes_out = self.sent,
            complete = self.sent == self.len,
            deliver_ms = self.started.elapsed().as_millis() as u64,
            "entrega"
        );
    }
}

/// Métricas de una petición, sin contenido.
#[derive(Default)]
struct Metrics {
    code: &'static str,
    format: String,
    bytes_in: u64,
    bytes_out: u64,
    disk_bytes: u64,
    units: usize,
    parents: usize,
    chunks: usize,
    notices: String,
    receive_ms: u64,
    child_ms: u64,
    max_rss_kib: u64,
}

async fn segmentations(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    let started = Instant::now();
    let id = app.next_id.fetch_add(1, Ordering::Relaxed);
    let mut m = Metrics {
        code: "ok",
        ..Metrics::default()
    };
    let response = tokio::select! {
        r = handle(&app, &headers, body, id, &mut m) => r,
        _ = cancelled(app.cancel.clone()) => {
            let mut c = Metrics::default();
            unavailable(&mut c, id, "cancelada por el apagado".into())
        }
    };
    tracing::info!(
        request = id,
        status = response.status().as_u16(),
        code = m.code,
        format = %m.format,
        bytes_in = m.bytes_in,
        bytes_out = m.bytes_out,
        disk_bytes = m.disk_bytes,
        units = m.units,
        parents = m.parents,
        chunks = m.chunks,
        notices = %m.notices,
        receive_ms = m.receive_ms,
        child_ms = m.child_ms,
        max_rss_kib = m.max_rss_kib,
        slots_busy = app.settings.slots - app.slots.available_permits(),
        ms = started.elapsed().as_millis() as u64,
        "segmentación"
    );
    response
}

async fn handle(app: &App, headers: &HeaderMap, body: Body, id: u64, m: &mut Metrics) -> Response {
    let s = &app.settings;
    let mut fail = |status, code: &'static str, message: String| {
        m.code = code;
        error(status, code, message)
    };
    if app.draining.load(Ordering::SeqCst) {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "La réplica se está apagando; se puede reenviar el mismo ZIP a otra.".into(),
        );
    }
    let zip = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/zip"));
    if !zip {
        return fail(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "El cuerpo debe enviarse con Content-Type: application/zip.".into(),
        );
    }
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > s.max_upload) {
        return fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "limit_exceeded",
            too_large(s.max_upload),
        );
    }
    let Ok(permit) = app.slots.clone().try_acquire_owned() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "El servicio no tiene capacidad libre; se puede reenviar el mismo ZIP.".into(),
        );
    };
    let dir = match tempfile::Builder::new()
        .prefix("req-")
        .tempdir_in(&s.work_dir)
    {
        Ok(d) => d,
        Err(e) => return unavailable(m, id, format!("área temporal: {e}")),
    };
    let input = dir.path().join("entrada.zip");
    let output = dir.path().join("salida.zip");

    // Copia el cuerpo por bloques y cuenta los bytes recibidos, dentro de su plazo.
    let t = Instant::now();
    let received = tokio::time::timeout(s.upload_timeout, receive(body, &input, s.max_upload))
        .await
        .unwrap_or(Err(Receive::TimedOut));
    m.receive_ms = t.elapsed().as_millis() as u64;
    let received = match received {
        Ok(n) => n,
        Err(Receive::TooLarge) => {
            return fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                "limit_exceeded",
                too_large(s.max_upload),
            );
        }
        Err(Receive::Client(e)) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                format!("cuerpo ilegible: {e}"),
            );
        }
        Err(Receive::TimedOut) => {
            return unavailable(m, id, "venció el plazo de la subida".into());
        }
        Err(Receive::Disk(e)) => {
            return unavailable(m, id, format!("escritura de la entrada: {e}"));
        }
    };
    m.bytes_in = received;
    if received == 0 {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "El cuerpo está vacío.".into(),
        );
    }

    let t = Instant::now();
    let outcome = run_child(s, dir.path(), &input, &output).await;
    m.child_ms = t.elapsed().as_millis() as u64;
    let outcome = match outcome {
        Ok(o) => o,
        Err(Fault::Limit(message)) => {
            m.code = "limit_exceeded";
            tracing::warn!(request = id, %message, "límite del proceso hijo");
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "limit_exceeded",
                "La entrada supera los límites de procesamiento de la réplica.",
            );
        }
        Err(Fault::Transient(e)) => return unavailable(m, id, format!("{e:#}")),
    };
    match outcome {
        Outcome::Ok {
            parent_count,
            chunk_count,
            format,
            unit_count,
            notices,
            max_rss_kib,
            ..
        } => {
            m.format = format;
            m.units = unit_count;
            m.parents = parent_count;
            m.chunks = chunk_count;
            m.max_rss_kib = max_rss_kib;
            m.notices = notices
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
        }
        Outcome::Refused {
            code,
            http,
            message,
            max_rss_kib,
        } => {
            m.max_rss_kib = max_rss_kib;
            let code: &'static str = match code.as_str() {
                "invalid_archive" => "invalid_archive",
                "limit_exceeded" => "limit_exceeded",
                "unsupported_profile" => "unsupported_profile",
                "unsupported_format" => "unsupported_format",
                _ => "invalid_bundle",
            };
            let status = StatusCode::from_u16(http).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
            return fail(status, code, message);
        }
        Outcome::Failed { message } => {
            tracing::error!(request = id, %message, "la segmentación no superó la verificación");
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "La entrega no superó la verificación y no se publica.".into(),
            );
        }
    }
    let file = match tokio::fs::File::open(&output).await {
        Ok(f) => f,
        Err(e) => return unavailable(m, id, format!("salida: {e}")),
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(e) => return unavailable(m, id, format!("salida: {e}")),
    };
    m.bytes_out = len;
    m.disk_bytes = received + len;
    let held = Arc::new(std::sync::Mutex::new(Some((dir, permit))));
    let watched = Arc::downgrade(&held);
    let (limit, cancel) = (s.download_timeout, cancelled(app.cancel.clone()));
    tokio::spawn(async move {
        tokio::select! { _ = tokio::time::sleep(limit) => {}, _ = cancel => {} }
        if let Some(held) = watched.upgrade()
            && release(&held)
        {
            tracing::warn!(
                request = id,
                "venció el plazo de la descarga; se libera la petición"
            );
        }
    });
    let stream = Delivery {
        inner: ReaderStream::new(file),
        held,
        expired: false,
        id,
        len,
        sent: 0,
        started: Instant::now(),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|e| unavailable(m, id, e.to_string()))
}

fn too_large(max: u64) -> String {
    format!("La entrada supera el máximo de {} MiB.", max / MIB)
}

fn unavailable(m: &mut Metrics, id: u64, detail: String) -> Response {
    tracing::warn!(request = id, %detail, "fallo transitorio");
    m.code = "temporarily_unavailable";
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "El servicio no pudo terminar la petición; se puede reenviar el mismo ZIP.",
    )
}

enum Receive {
    TooLarge,
    TimedOut,
    Client(String),
    Disk(std::io::Error),
}

async fn receive(body: Body, path: &Path, max: u64) -> Result<u64, Receive> {
    use http_body_util::BodyExt;
    let mut file = tokio::fs::File::create(path).await.map_err(Receive::Disk)?;
    let mut body = body.into_data_stream();
    let mut n = 0u64;
    while let Some(chunk) = body.frame().await {
        let frame = chunk.map_err(|e| Receive::Client(e.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        n += data.len() as u64;
        if n > max {
            return Err(Receive::TooLarge);
        }
        file.write_all(&data).await.map_err(Receive::Disk)?;
    }
    file.sync_all().await.map_err(Receive::Disk)?;
    Ok(n)
}

/// Causa por la que el hijo no dejó un resultado.
enum Fault {
    /// Terminó por uno de sus límites de recursos.
    Limit(String),
    /// Falló al iniciar, venció su plazo, terminó por una señal externa o no informó.
    Transient(anyhow::Error),
}

/// Salida de error del hijo que se conserva para diagnosticar un límite.
const STDERR_KEEP: usize = 64 * 1024;

/// Ejecuta el hijo con un entorno mínimo y los topes del supervisor, y lee su resultado.
/// Si vence el plazo o se cancela la petición, el hijo termina con ella.
async fn run_child(
    s: &Settings,
    dir: &Path,
    input: &Path,
    output: &Path,
) -> Result<Outcome, Fault> {
    let mut command = tokio::process::Command::new(&s.exe);
    command.env_clear();
    for key in ["PATH", "RUST_LOG"] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    let l = &s.child;
    command
        .arg("segment")
        .arg(input)
        .arg(output)
        .current_dir(dir)
        .env("TMPDIR", dir)
        .env(PARENT_VAR, s.caps.parent_max.to_string())
        .env(CHILD_VAR, s.caps.child_max.to_string())
        .env("OKF_SEG_MAX_ZIP_ENTRIES", s.limits.entries.to_string())
        .env(
            "OKF_SEG_MAX_ZIP_ENTRY_MB",
            (s.limits.entry_bytes / MIB).to_string(),
        )
        .env(
            "OKF_SEG_MAX_ZIP_TOTAL_MB",
            (s.limits.total_bytes / MIB).to_string(),
        )
        .env("OKF_SEG_MAX_MEMORY_MB", l.memory_mb.to_string())
        .env("OKF_SEG_MAX_CPU_S", l.cpu_s.to_string())
        .env("OKF_SEG_MAX_OUTPUT_MB", l.output_mb.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("no se pudo iniciar el proceso hijo")
        .map_err(Fault::Transient)?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let run = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let read_out = async {
            if let Some(o) = stdout.as_mut() {
                let _ = o.read_to_end(&mut out).await;
            }
        };
        let read_err = async {
            if let Some(e) = stderr.as_mut() {
                let mut buf = [0u8; 8192];
                while let Ok(n) = e.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    // Solo el final: el mensaje de un límite llega al terminar.
                    err.extend_from_slice(&buf[..n]);
                    if err.len() > STDERR_KEEP {
                        err.drain(..err.len() - STDERR_KEEP);
                    }
                }
            }
        };
        let ((), (), status) = tokio::join!(read_out, read_err, child.wait());
        (status, out, err)
    };
    let (status, out, err) = tokio::time::timeout(s.timeout, run)
        .await
        .map_err(|_| Fault::Transient(anyhow::anyhow!("el proceso hijo superó su plazo")))?;
    let status = status
        .context("espera del proceso hijo")
        .map_err(Fault::Transient)?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        if let Some(message) = crate::isolation::limit_failure(status, &err, l) {
            return Err(Fault::Limit(message));
        }
        return Err(Fault::Transient(anyhow::anyhow!(
            "el proceso hijo terminó con {status}"
        )));
    }
    let text = String::from_utf8_lossy(&out);
    let line = text.lines().last().unwrap_or_default();
    serde_json::from_str(line)
        .context("resultado ilegible del proceso hijo")
        .map_err(Fault::Transient)
}
