//! Servidor HTTP del segmentador (especificación, §1; arquitectura técnica, §1 y §2;
//! plan 5, SEG3).
//!
//! `POST /v1/segmentations` recibe el ZIP publicado por el conversor. El servidor
//! comprueba el tipo de contenido, reserva un cupo, copia el cuerpo por bloques a un
//! directorio privado de la petición y ejecuta un proceso hijo (`okf-segmenter
//! segment`) que admite, segmenta, escribe y verifica. Solo cuando el hijo informa del
//! éxito abre la salida y responde `200 application/zip` con su longitud; el directorio
//! y el cupo se liberan al terminar la descarga.
use crate::config::{CHILD_VAR, Caps, PARENT_VAR, Vars};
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
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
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
    /// Ejecutable del proceso hijo.
    pub exe: PathBuf,
}

const MIB: u64 = 1 << 20;

impl Settings {
    pub fn from_vars(vars: &Vars) -> Result<Self> {
        Ok(Settings {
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
            timeout: Duration::from_secs(vars.number("OKF_SEG_TIMEOUT_S", 300)?),
            exe: std::env::current_exe().context("ruta del ejecutable")?,
        })
    }
}

struct App {
    settings: Settings,
    slots: Arc<Semaphore>,
}

/// Rutas del servicio. Prepara el área temporal: la crea y borra los restos de una
/// ejecución anterior antes de admitir tráfico.
pub fn router(settings: Settings) -> Result<Router> {
    std::fs::create_dir_all(&settings.work_dir).with_context(|| {
        format!(
            "no se pudo crear el área temporal {}",
            settings.work_dir.display()
        )
    })?;
    for entry in std::fs::read_dir(&settings.work_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("req-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let app = Arc::new(App {
        slots: Arc::new(Semaphore::new(settings.slots)),
        settings,
    });
    Ok(Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/v1/segmentations", post(segmentations))
        .layer(DefaultBodyLimit::disable())
        .with_state(app))
}

/// Arranca el servicio y lo detiene con SIGINT o SIGTERM, tras las peticiones activas.
pub async fn serve(settings: Settings) -> Result<()> {
    let addr = settings.addr.clone();
    let caps = settings.caps;
    let app = router(settings)?;
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("no se pudo escuchar en {addr}"))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        parent_max_tokens = caps.parent_max,
        child_max_tokens = caps.child_max,
        "segmentador escuchando"
    );
    println!("escuchando en {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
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
    },
    Refused {
        code: String,
        http: u16,
        message: String,
    },
    Failed {
        message: String,
    },
}

/// Ejecuta la segmentación en el proceso hijo y escribe su resultado en la salida
/// estándar. Los topes y límites llegan del supervisor por el entorno.
pub fn child(input: &Path, output: &Path) -> Outcome {
    let vars = Vars::default();
    let settings = (|| -> Result<(Caps, Limits)> {
        Ok((
            Caps::from_lookup(|n| vars.get(n))?,
            Limits {
                entries: vars.number("OKF_SEG_MAX_ZIP_ENTRIES", 20_000)? as usize,
                entry_bytes: vars.number("OKF_SEG_MAX_ZIP_ENTRY_MB", 512)? * MIB,
                total_bytes: vars.number("OKF_SEG_MAX_ZIP_TOTAL_MB", 2048)? * MIB,
            },
        ))
    })();
    let (caps, limits) = match settings {
        Ok(s) => s,
        Err(e) => {
            return Outcome::Failed {
                message: format!("{e:#}"),
            };
        }
    };
    match crate::segment(input, output, &caps, limits) {
        Ok(s) => Outcome::Ok {
            result_id: s.result_id,
            parent_count: s.parent_count,
            chunk_count: s.chunk_count,
            segmentation_status: s.segmentation_status.into(),
        },
        Err(crate::Failure::Refused(r)) => Outcome::Refused {
            code: r.code.as_str().into(),
            http: r.code.http_status(),
            message: r.message,
        },
        Err(crate::Failure::Internal(e)) => Outcome::Failed {
            message: format!("{e:#}"),
        },
    }
}

/// Cuerpo de la respuesta que mantiene vivos el directorio de la petición y el cupo
/// hasta que termina la transferencia o se desconecta el cliente.
struct Delivery {
    inner: ReaderStream<tokio::fs::File>,
    _dir: tempfile::TempDir,
    _permit: OwnedSemaphorePermit,
}

impl Stream for Delivery {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

async fn segmentations(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    let started = Instant::now();
    let response = handle(&app, &headers, body).await;
    tracing::info!(
        status = response.status().as_u16(),
        ms = started.elapsed().as_millis() as u64,
        "segmentación"
    );
    response
}

async fn handle(app: &App, headers: &HeaderMap, body: Body) -> Response {
    let s = &app.settings;
    let zip = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/zip"));
    if !zip {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "El cuerpo debe enviarse con Content-Type: application/zip.",
        );
    }
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > s.max_upload) {
        return too_large(s.max_upload);
    }
    let Ok(permit) = app.slots.clone().try_acquire_owned() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "El servicio no tiene capacidad libre; se puede reenviar el mismo ZIP.",
        );
    };
    let dir = match tempfile::Builder::new()
        .prefix("req-")
        .tempdir_in(&s.work_dir)
    {
        Ok(d) => d,
        Err(e) => return unavailable(format!("área temporal: {e}")),
    };
    let input = dir.path().join("entrada.zip");
    let output = dir.path().join("salida.zip");

    // Copia el cuerpo por bloques y cuenta los bytes recibidos.
    let received = match receive(body, &input, s.max_upload).await {
        Ok(n) => n,
        Err(Receive::TooLarge) => return too_large(s.max_upload),
        Err(Receive::Client(e)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                format!("cuerpo ilegible: {e}"),
            );
        }
        Err(Receive::Disk(e)) => return unavailable(format!("escritura de la entrada: {e}")),
    };
    if received == 0 {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "El cuerpo está vacío.",
        );
    }

    let outcome = match run_child(s, &input, &output).await {
        Ok(o) => o,
        Err(e) => return unavailable(format!("{e:#}")),
    };
    match outcome {
        Outcome::Ok { .. } => {}
        Outcome::Refused {
            code,
            http,
            message,
        } => {
            let code: &'static str = match code.as_str() {
                "invalid_archive" => "invalid_archive",
                "limit_exceeded" => "limit_exceeded",
                "unsupported_profile" => "unsupported_profile",
                "unsupported_format" => "unsupported_format",
                _ => "invalid_bundle",
            };
            let status = StatusCode::from_u16(http).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
            return error(status, code, message);
        }
        Outcome::Failed { message } => {
            tracing::error!(%message, "la segmentación no superó la verificación");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "La entrega no superó la verificación y no se publica.",
            );
        }
    }
    let file = match tokio::fs::File::open(&output).await {
        Ok(f) => f,
        Err(e) => return unavailable(format!("salida: {e}")),
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return unavailable(format!("salida: {e}")),
    };
    let stream = Delivery {
        inner: ReaderStream::new(file),
        _dir: dir,
        _permit: permit,
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|e| unavailable(e.to_string()))
}

fn too_large(max: u64) -> Response {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "limit_exceeded",
        format!("La entrada supera el máximo de {} MiB.", max / MIB),
    )
}

fn unavailable(detail: String) -> Response {
    tracing::warn!(%detail, "fallo transitorio");
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "El servicio no pudo terminar la petición; se puede reenviar el mismo ZIP.",
    )
}

enum Receive {
    TooLarge,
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

/// Ejecuta el hijo con un entorno mínimo y los topes del supervisor, y lee su resultado.
async fn run_child(s: &Settings, input: &Path, output: &Path) -> Result<Outcome> {
    let mut command = tokio::process::Command::new(&s.exe);
    command.env_clear();
    for key in ["PATH", "TMPDIR", "RUST_LOG"] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    command
        .arg("segment")
        .arg(input)
        .arg(output)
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
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    let child = command
        .spawn()
        .context("no se pudo iniciar el proceso hijo")?;
    let out = tokio::time::timeout(s.timeout, child.wait_with_output())
        .await
        .context("el proceso hijo superó su plazo")??;
    anyhow::ensure!(
        out.status.success(),
        "el proceso hijo terminó con {}",
        out.status
    );
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.lines().last().unwrap_or_default();
    serde_json::from_str(line).context("resultado ilegible del proceso hijo")
}
