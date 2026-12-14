//! Aislamiento del proceso hijo de cada petición (plan 5, SEG6; arquitectura técnica,
//! «Aislamiento y ciclo de vida»). Sigue el precedente del conversor (plan 2, C4).
//!
//! Antes de abrir el ZIP, el hijo se impone límites de memoria, CPU, tamaño de archivo
//! y descriptores; en Linux restringe además los archivos con Landlock al directorio de
//! su petición y bloquea los sockets con seccomp. Lo hereda cualquier hilo posterior.
use anyhow::{Context, Result};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::{path::Path, process::ExitStatus};

/// Límites del hijo, en las unidades de sus variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildLimits {
    /// Memoria máxima en MiB (`OKF_SEG_MAX_MEMORY_MB`).
    pub memory_mb: u64,
    /// Tiempo de CPU en segundos (`OKF_SEG_MAX_CPU_S`).
    pub cpu_s: u64,
    /// Tamaño máximo de un archivo escrito, en MiB (`OKF_SEG_MAX_OUTPUT_MB`).
    pub output_mb: u64,
}

/// Descriptores abiertos que necesita una petición: entrada, salida y temporales.
const OPEN_FILES: u64 = 256;
const MIB: u64 = 1 << 20;

fn limit(resource: Resource, soft: u64, hard: u64) -> Result<()> {
    let inherited = getrlimit(resource);
    let hard = hard.min(inherited.maximum.unwrap_or(u64::MAX));
    setrlimit(
        resource,
        Rlimit {
            current: Some(soft.min(hard)),
            maximum: Some(hard),
        },
    )
    .with_context(|| format!("no se pudo imponer {resource:?}"))
}

fn resource_limits(l: &ChildLimits) -> Result<()> {
    // El espacio de direcciones incluye reservas de pilas y bibliotecas: se concede el
    // doble más un margen. En macOS no ofrece garantía y no se configura.
    #[cfg(target_os = "linux")]
    {
        let address = l
            .memory_mb
            .saturating_mul(2)
            .saturating_add(128)
            .saturating_mul(MIB);
        limit(Resource::As, address, address)?;
    }
    limit(Resource::Cpu, l.cpu_s, l.cpu_s.saturating_add(1))?;
    let file = l.output_mb.saturating_mul(MIB);
    limit(Resource::Fsize, file, file)?;
    limit(Resource::Nofile, OPEN_FILES, OPEN_FILES)?;
    limit(Resource::Core, 0, 0)?;
    Ok(())
}

/// Aplica los límites y las restricciones al proceso actual. `request` es el directorio
/// privado de la petición, con la entrada y la salida.
pub fn apply(l: &ChildLimits, request: &Path) -> Result<()> {
    resource_limits(l)?;
    restrict_files(request)?;
    restrict_network()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn restrict_files(request: &Path) -> Result<()> {
    use landlock::{
        ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus,
    };
    let abi = ABI::V3;
    let access = AccessFs::ReadFile
        | AccessFs::ReadDir
        | AccessFs::WriteFile
        | AccessFs::RemoveFile
        | AccessFs::MakeReg
        | AccessFs::Truncate;
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .create()?
        .add_rule(PathBeneath::new(PathFd::new(request)?, access))?
        .restrict_self()?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        tracing::warn!(?status, "restricción Landlock incompleta");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn restrict_files(_request: &Path) -> Result<()> {
    Ok(())
}

/// El hijo no necesita red: `socket`, `socketpair`, `connect`, `ptrace` e `io_uring`
/// devuelven EPERM.
#[cfg(target_os = "linux")]
fn restrict_network() -> Result<()> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => 0xc000003e,
        "aarch64" => 0xc00000b7,
        other => anyhow::bail!("seccomp no implementado para {other}"),
    };
    let statement = |code: u32, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |code: u32, k, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let mut filter = vec![
        statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 4), // seccomp_data.arch
        jump(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, arch, 1, 0),
        statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_KILL_PROCESS),
        statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0), // seccomp_data.nr
        // Rechaza la ABI x32: comparte arch con x86_64, pero cambia números de syscall.
        jump(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            0x40000000,
            0,
            1,
        ),
        statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_KILL_PROCESS),
    ];
    for syscall in [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_ptrace,
        libc::SYS_io_uring_setup,
    ] {
        filter.push(jump(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            syscall as u32,
            0,
            1,
        ));
        filter.push(statement(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ));
    }
    filter.push(statement(
        libc::BPF_RET | libc::BPF_K,
        libc::SECCOMP_RET_ALLOW,
    ));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: el filtro vive durante prctl, el kernel copia sus instrucciones, y
    // no_new_privs solo reduce permisos del proceso actual y sus descendientes.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        || unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("no se pudo aislar la red del proceso hijo");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn restrict_network() -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn landlock_abi() -> i64 {
    // Consulta sin modificar el proceso: NULL, tamaño 0, CREATE_RULESET_VERSION=1.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            1u32,
        )
    }
}

/// Registra al arrancar qué aislamiento ofrece el sistema.
pub fn log_support() {
    #[cfg(target_os = "linux")]
    {
        let abi = landlock_abi();
        if abi < 1 {
            tracing::warn!(
                "Landlock no disponible; siguen activos los rlimits, el plazo y seccomp sin sockets"
            );
        } else {
            tracing::info!(abi, "Landlock disponible para el proceso hijo");
        }
    }
    #[cfg(not(target_os = "linux"))]
    tracing::info!(
        "Landlock, seccomp y RLIMIT_AS no aplicables; activos los otros rlimits y el plazo"
    );
}

/// Memoria residente máxima del proceso actual, en KiB.
pub fn max_rss_kib() -> u64 {
    // SAFETY: getrusage solo escribe en la estructura que se le pasa.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return 0;
    }
    let raw = usage.ru_maxrss.max(0) as u64;
    // macOS informa en bytes; Linux, en KiB.
    if cfg!(target_os = "macos") {
        raw / 1024
    } else {
        raw
    }
}

/// Describe la terminación del hijo por uno de sus límites, si es el caso.
pub fn limit_failure(status: ExitStatus, stderr: &str, l: &ChildLimits) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    match status.signal() {
        Some(libc::SIGXCPU) => Some(format!(
            "la segmentación superó el límite de CPU de {} s",
            l.cpu_s
        )),
        Some(libc::SIGXFSZ) => Some(format!(
            "la entrega superó el límite de archivo de {} MiB",
            l.output_mb
        )),
        Some(libc::SIGABRT)
            if stderr.contains("memory allocation of ") && stderr.contains("bytes failed") =>
        {
            Some(format!(
                "la segmentación superó el límite de memoria de {} MiB",
                l.memory_mb
            ))
        }
        _ => None,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    const LIMITS: ChildLimits = ChildLimits {
        memory_mb: 128,
        cpu_s: 60,
        output_mb: 1,
    };

    #[test]
    fn isolated_probe() {
        let Ok(mode) = std::env::var("RUST_TEST_ISOLATION") else {
            return;
        };
        let root = std::path::PathBuf::from(std::env::var_os("RUST_TEST_ISOLATION_DIR").unwrap());
        apply(&LIMITS, &root.join("req-a")).unwrap();
        match mode.as_str() {
            "memory" => {
                std::hint::black_box(Vec::<u8>::with_capacity(1024 * 1024 * 1024));
            }
            "file" => {
                fs::write(root.join("req-a/large"), vec![0; 2 * 1024 * 1024]).unwrap();
            }
            "paths" => {
                assert_eq!(fs::read(root.join("req-a/entrada.zip")).unwrap(), b"zip");
                fs::write(root.join("req-a/salida.zip"), b"ok").unwrap();
                assert!(fs::read(root.join("req-b/entrada.zip")).is_err());
                assert!(fs::write(root.join("req-b/salida.zip"), b"no").is_err());
                assert!(fs::read_dir(root.join("req-b")).is_err());
                assert!(fs::write(root.join("fuera"), b"no").is_err());
            }
            "network" => {
                for domain in [libc::AF_INET, libc::AF_INET6, libc::AF_UNIX] {
                    assert_eq!(unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) }, -1);
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EPERM)
                    );
                }
            }
            _ => panic!("modo desconocido"),
        }
    }

    #[test]
    fn operating_system_enforces_memory_file_paths_and_network() {
        let tmp = tempfile::tempdir().unwrap();
        for req in ["req-a", "req-b"] {
            fs::create_dir(tmp.path().join(req)).unwrap();
            fs::write(tmp.path().join(req).join("entrada.zip"), b"zip").unwrap();
        }
        for mode in ["memory", "file", "paths", "network"] {
            if mode == "paths" && landlock_abi() < 1 {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "la CI debe comprobar Landlock activo"
                );
                eprintln!("Landlock no disponible: comprobación de rutas pendiente");
                continue;
            }
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "isolation::tests::isolated_probe", "--nocapture"])
                .env("RUST_TEST_ISOLATION", mode)
                .env("RUST_TEST_ISOLATION_DIR", tmp.path())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if matches!(mode, "paths" | "network") {
                assert!(out.status.success(), "{mode}: {stderr}");
            } else {
                assert!(
                    limit_failure(out.status, &stderr, &LIMITS).is_some(),
                    "{mode}: {:?}: {stderr}",
                    out.status
                );
            }
        }
    }
}
