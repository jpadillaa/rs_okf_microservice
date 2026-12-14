//! Ciclo de vida del supervisor (plan 5, SEG6): interrupciones, plazos, reinicio,
//! apagado, réplicas independientes y registros sin contenido.
use okf_bundle::Limits;
use okf_segmenter::{config::Caps, isolation::ChildLimits, server::Settings};
use serde_json::Value;
use std::{
    fs,
    io::{Cursor, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use zip::ZipArchive;

const EXE: &str = env!("CARGO_BIN_EXE_okf-segmenter");

fn settings(work: &Path) -> Settings {
    Settings {
        addr: "127.0.0.1:0".into(),
        work_dir: work.to_path_buf(),
        caps: Caps::default(),
        limits: Limits {
            entries: 20_000,
            entry_bytes: 512 << 20,
            total_bytes: 2048 << 20,
        },
        max_upload: 512 << 20,
        slots: 1,
        timeout: Duration::from_secs(60),
        upload_timeout: Duration::from_secs(60),
        download_timeout: Duration::from_secs(60),
        shutdown_grace: Duration::from_secs(10),
        child: ChildLimits {
            memory_mb: 2048,
            cpu_s: 60,
            output_mb: 1024,
        },
        exe: PathBuf::from(EXE),
    }
}

fn bundle(dir: &Path) -> Vec<u8> {
    let path = okf_microservice::convert_for_tests(
        Path::new("../../examples/pdf/muestras/breve.pdf"),
        dir,
    )
    .unwrap();
    fs::read(path).unwrap()
}

/// Ejecutable del hijo que, la primera vez, ejecuta `first` en lugar del real.
fn script(dir: &Path, first: &str) -> PathBuf {
    let mark = dir.join("primera-vez");
    let path = dir.join("hijo.sh");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nif [ -e '{m}' ]; then exec '{EXE}' \"$@\"; fi\n: > '{m}'\n{first}\n",
            m = mark.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct Server {
    addr: std::net::SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn start(s: Settings) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(okf_segmenter::server::serve_on(listener, s, async {
        let _ = rx.await;
    }));
    Server {
        addr,
        stop: Some(tx),
        task,
    }
}

fn head(addr: std::net::SocketAddr, len: usize) -> String {
    format!(
        "POST /v1/segmentations HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/zip\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
}

/// Petición completa: estado y cuerpo, o `None` si la conexión se cortó.
async fn post(addr: std::net::SocketAddr, body: &[u8]) -> Option<(u16, Vec<u8>)> {
    let mut c = TcpStream::connect(addr).await.ok()?;
    c.write_all(head(addr, body.len()).as_bytes()).await.ok()?;
    c.write_all(body).await.ok()?;
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).await.ok()?;
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&raw[..end]).to_string();
    let status: u16 = headers.split(' ').nth(1)?.parse().ok()?;
    let body = raw[end + 4..].to_vec();
    let len: Option<usize> = headers
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_owned)
        })
        .and_then(|v| v.trim().parse().ok());
    if len.is_some_and(|n| n != body.len()) {
        return None;
    }
    Some((status, body))
}

fn requests(work: &Path) -> usize {
    fs::read_dir(work)
        .map(|d| {
            d.filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with("req-"))
            })
            .count()
        })
        .unwrap_or(0)
}

/// Espera a que se liberen el cupo y el espacio: el área queda vacía y una petición
/// íntegra termina con 200.
async fn recovers(addr: std::net::SocketAddr, work: &Path, zip: &[u8]) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if requests(work) == 0
            && let Some((200, body)) = post(addr, zip).await
        {
            assert!(ZipArchive::new(Cursor::new(body)).is_ok());
            assert_eq!(requests(work), 0, "la entrega deja su directorio");
            return;
        }
        assert!(
            Instant::now() < until,
            "no se recuperaron el cupo y el espacio"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn interrupted_upload_and_cut_download_release_slot_and_space() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let zip = bundle(tmp.path());
    let server = start(settings(&work)).await;

    // Subida interrumpida a la mitad.
    let mut c = TcpStream::connect(server.addr).await.unwrap();
    c.write_all(head(server.addr, zip.len()).as_bytes())
        .await
        .unwrap();
    c.write_all(&zip[..zip.len() / 2]).await.unwrap();
    drop(c);
    recovers(server.addr, &work, &zip).await;

    // Descarga cortada tras los primeros bytes.
    let mut c = TcpStream::connect(server.addr).await.unwrap();
    c.write_all(head(server.addr, zip.len()).as_bytes())
        .await
        .unwrap();
    c.write_all(&zip).await.unwrap();
    let mut first = [0u8; 64];
    c.read_exact(&mut first).await.unwrap();
    drop(c);
    recovers(server.addr, &work, &zip).await;

    // Cliente que no lee: al vencer el plazo de la descarga se liberan cupo y espacio,
    // aunque la conexión siga abierta. La entrega de XLSX supera los búferes del socket.
    let big = fs::read(
        okf_microservice::convert_for_tests(
            Path::new("../../examples/xlsx/muestras/ventas_trimestrales.xlsx"),
            tmp.path(),
        )
        .unwrap(),
    )
    .unwrap();
    let mut s = settings(&tmp.path().join("lento"));
    s.download_timeout = Duration::from_secs(1);
    let slow_work = s.work_dir.clone();
    let slow = start(s).await;
    let mut stalled = TcpStream::connect(slow.addr).await.unwrap();
    stalled
        .write_all(head(slow.addr, big.len()).as_bytes())
        .await
        .unwrap();
    stalled.write_all(&big).await.unwrap();
    recovers(slow.addr, &slow_work, &zip).await;
    drop(stalled);
}

#[tokio::test]
async fn a_killed_or_late_child_releases_slot_and_space() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = bundle(tmp.path());
    for (name, first, timeout) in [
        ("terminado", "kill -9 $$", 60),
        ("plazo", "exec sleep 30", 1),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        let work = dir.join("work");
        let mut s = settings(&work);
        s.exe = script(&dir, first);
        s.timeout = Duration::from_secs(timeout);
        let server = start(s).await;
        let started = Instant::now();
        let (status, body) = post(server.addr, &zip).await.unwrap();
        assert_eq!(status, 503, "{name}");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], "temporarily_unavailable");
        assert!(started.elapsed() < Duration::from_secs(20), "{name}");
        assert_eq!(requests(&work), 0, "{name}: quedan restos");
        // El reintento con el ZIP íntegro termina.
        recovers(server.addr, &work, &zip).await;
    }
}

#[test]
fn startup_removes_only_the_replica_leftovers() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    fs::create_dir_all(work.join("req-anterior/sub")).unwrap();
    fs::write(work.join("req-anterior/sub/salida.zip"), b"resto").unwrap();
    fs::write(work.join("ajeno.txt"), b"no es de la replica").unwrap();
    let _router = okf_segmenter::server::router(settings(&work)).unwrap();
    assert!(!work.join("req-anterior").exists());
    assert!(work.join("ajeno.txt").exists());
}

#[tokio::test]
async fn shutdown_closes_admission_and_respects_the_grace_period() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = bundle(tmp.path());

    // Una petición activa termina dentro del plazo; las nuevas ya no se admiten.
    let dir = tmp.path().join("plazo-suficiente");
    fs::create_dir_all(&dir).unwrap();
    let work = dir.join("work");
    let mut s = settings(&work);
    s.exe = script(&dir, &format!("sleep 1; exec '{EXE}' \"$@\""));
    let mut server = start(s).await;
    let addr = server.addr;
    let z = zip.clone();
    let active = tokio::spawn(async move { post(addr, &z).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = server.stop.take().unwrap().send(());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !matches!(post(addr, &zip).await, Some((200, _))),
        "se admitió una petición durante el apagado"
    );
    let (status, body) = active.await.unwrap().unwrap();
    assert_eq!(status, 200);
    assert!(ZipArchive::new(Cursor::new(body)).is_ok());
    tokio::time::timeout(Duration::from_secs(10), server.task)
        .await
        .expect("el servicio no terminó")
        .unwrap()
        .unwrap();
    assert_eq!(requests(&work), 0);

    // Al vencer el plazo, la petición activa se cancela y no deja restos.
    let dir = tmp.path().join("plazo-vencido");
    fs::create_dir_all(&dir).unwrap();
    let work = dir.join("work");
    let mut s = settings(&work);
    s.exe = script(&dir, "exec sleep 30");
    s.shutdown_grace = Duration::from_secs(1);
    let mut server = start(s).await;
    let addr = server.addr;
    let z = zip.clone();
    let active = tokio::spawn(async move { post(addr, &z).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let _ = server.stop.take().unwrap().send(());
    tokio::time::timeout(Duration::from_secs(10), server.task)
        .await
        .expect("el servicio no respetó el plazo")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(8));
    if let Some((status, _)) = active.await.unwrap() {
        assert_eq!(status, 503);
    }
    let until = Instant::now() + Duration::from_secs(5);
    while requests(&work) > 0 {
        assert!(Instant::now() < until, "la petición cancelada deja restos");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Copia el ZIP añadiendo `access` y `document_key` al frontmatter de `documento.md` y
/// del informe, que deben coincidir. `access` es una cadena JSON.
fn with_scope(src: &[u8], access: &str, key: &str) -> Vec<u8> {
    let mut original = ZipArchive::new(Cursor::new(src)).unwrap();
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..original.len() {
        let mut e = original.by_index(i).unwrap();
        let name = e.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        e.read_to_end(&mut bytes).unwrap();
        if name == "documento.md" || name == "conversion-report.md" {
            let text = String::from_utf8(bytes).unwrap();
            let text = text.replacen(
                "---\n",
                &format!("---\ndocument_key: \"{key}\"\naccess: '{access}'\n"),
                1,
            );
            bytes = text.into_bytes();
        }
        out.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        out.write_all(&bytes).unwrap();
    }
    out.finish().unwrap().into_inner()
}

fn entry(zip: &[u8], name: &str) -> String {
    let mut z = ZipArchive::new(Cursor::new(zip)).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

#[tokio::test]
async fn two_replicas_agree_and_keep_each_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = bundle(tmp.path());
    let a = start(settings(&tmp.path().join("a"))).await;
    let b = start(settings(&tmp.path().join("b"))).await;
    let (ra, rb) = tokio::join!(post(a.addr, &zip), post(b.addr, &zip));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!((ra.0, rb.0), (200, 200));
    assert_eq!(ra.1, rb.1, "dos réplicas entregan bytes distintos");
    let plain: Value = serde_json::from_str(&entry(&ra.1, "manifest.json")).unwrap();
    assert!(plain.get("access").is_none() && plain.get("document_key").is_none());
    assert!(
        entry(&ra.1, "chunks.jsonl")
            .lines()
            .all(|l| !l.contains("\"access\"") && !l.contains("\"document_key\""))
    );

    // El mismo contenido con dos ámbitos: cada entrega conserva el suyo.
    let scopes = [
        (r#"{"grupos": ["equipo α"],  "nivel": "lectura"}"#, "doc-1"),
        (r#"{"grupos":["público"]}"#, "doc-2"),
    ];
    let za = with_scope(&zip, scopes[0].0, scopes[0].1);
    let zb = with_scope(&zip, scopes[1].0, scopes[1].1);
    let (ra, rb) = tokio::join!(post(a.addr, &za), post(b.addr, &zb));
    for ((status, body), (access, key)) in [ra.unwrap(), rb.unwrap()].into_iter().zip(scopes) {
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let m: Value = serde_json::from_str(&entry(&body, "manifest.json")).unwrap();
        assert_eq!(m["access"], access);
        assert_eq!(m["document_key"], key);
        for line in entry(&body, "chunks.jsonl").lines() {
            let c: Value = serde_json::from_str(line).unwrap();
            assert_eq!(c["access"].as_str().unwrap().as_bytes(), access.as_bytes());
            assert_eq!(c["document_key"], key);
        }
    }
}

#[tokio::test]
async fn logs_carry_no_content_scope_or_identifiers() {
    use std::process::{Command, Stdio};
    let tmp = tempfile::tempdir().unwrap();
    let access = r#"{"grupo": "ACCESO-RECONOCIBLE-Ω7"}"#;
    let key = "CLAVE-RECONOCIBLE-73";
    let zip = with_scope(&bundle(tmp.path()), access, key);
    let mut child = Command::new(EXE)
        .args(["--env-file", "/dev/null", "serve"])
        .env("OKF_SEG_ADDR", "127.0.0.1:0")
        .env("OKF_SEG_WORK_DIR", tmp.path().join("work"))
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    // La primera línea con la dirección llega antes de admitir tráfico.
    let mut seen = Vec::new();
    let addr = loop {
        let mut b = [0u8; 1];
        assert_eq!(stdout.read(&mut b).unwrap(), 1, "el servicio no arrancó");
        seen.push(b[0]);
        let text = String::from_utf8_lossy(&seen).to_string();
        if let Some(line) = text.lines().find(|l| l.starts_with("escuchando en "))
            && text.ends_with('\n')
        {
            break line["escuchando en ".len()..].trim().parse().unwrap();
        }
    };
    let (status, body) = post(addr, &zip).await.unwrap();
    assert_eq!(status, 200);
    // SIGTERM: apagado ordenado.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let mut rest = Vec::new();
    stdout.read_to_end(&mut rest).unwrap();
    let mut err = Vec::new();
    child.stderr.take().unwrap().read_to_end(&mut err).unwrap();
    assert!(child.wait().unwrap().success());
    let logs = format!(
        "{}{}{}",
        String::from_utf8_lossy(&seen),
        String::from_utf8_lossy(&rest),
        String::from_utf8_lossy(&err)
    );
    assert!(
        logs.contains("segmentación") && logs.contains("request="),
        "{logs}"
    );
    let manifest: Value = serde_json::from_str(&entry(&body, "manifest.json")).unwrap();
    let first: Value =
        serde_json::from_str(entry(&body, "chunks.jsonl").lines().next().unwrap()).unwrap();
    let text = first["text"].as_str().unwrap();
    let sample: String = text.chars().take(24).collect();
    for secret in [
        "ACCESO-RECONOCIBLE-Ω7",
        key,
        manifest["result_id"].as_str().unwrap(),
        manifest["conversion_id"].as_str().unwrap(),
        first["chunk_id"].as_str().unwrap(),
        first["parent_id"].as_str().unwrap(),
        first["unit_id"].as_str().unwrap(),
        sample.as_str(),
    ] {
        assert!(!logs.contains(secret), "el registro contiene «{secret}»");
    }
}
