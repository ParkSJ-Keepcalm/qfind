//! qfind-svc: indexes local NTFS drives and streams changes to the app.
//!
//! qfind-svc install     register + start the service (elevated)
//! qfind-svc uninstall   stop + remove it (elevated)
//! qfind-svc console     run in the foreground for testing (elevated)
//! (no arguments)        entry point used by the Service Control Manager

mod engine;
mod log;
mod server;

use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

const NAME: &str = "qfind";
const DISPLAY: &str = "qfind 파일 검색 색인";

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let result = match arg.as_str() {
        "install" => install(),
        "uninstall" => uninstall(),
        "console" => {
            // `console SECONDS`: stop by itself after that long (an elevated
            // test process cannot be stopped from a normal shell).
            let stop = Arc::new(AtomicBool::new(false));
            if let Some(secs) = std::env::args().nth(2).and_then(|s| s.parse::<u64>().ok()) {
                let s = stop.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(secs));
                    s.store(true, Ordering::Relaxed);
                });
            }
            run(stop);
            Ok(())
        }
        _ => service_dispatcher::start(NAME, ffi_service_main).map_err(|e| e.to_string()),
    };
    if let Err(e) = result {
        eprintln!("qfind-svc {arg}: {e}");
        std::process::exit(1);
    }
}

/// Start one worker per local NTFS drive and the pipe server; return when
/// `stop` is set and the workers have saved their snapshots.
fn run(stop: Arc<AtomicBool>) {
    let drives: Vec<_> = qfind_win::drives::list(Duration::from_secs(5))
        .into_iter()
        .filter(|d| d.kind == qfind_win::drives::DriveKind::LocalNtfs)
        .collect();
    log::write(&format!(
        "started; local NTFS drives: {}",
        drives.iter().map(|d| d.letter().to_string()).collect::<Vec<_>>().join(" ")
    ));
    let shared: Vec<_> = drives.iter().map(|d| engine::Shared::new(d.drive)).collect();
    let workers: Vec<_> = shared
        .iter()
        .map(|s| {
            let (s, stop) = (s.clone(), stop.clone());
            std::thread::Builder::new()
                .name(format!("drive-{}", (b'A' + s.drive) as char))
                .spawn(move || engine::run(s, stop))
                .expect("spawn worker")
        })
        .collect();
    let for_server = shared.clone();
    std::thread::Builder::new().name("pipe".into()).spawn(move || server::serve(for_server)).ok();
    for w in workers {
        let _ = w.join();
    }
    log::write("stopped");
}

define_windows_service!(ffi_service_main, service_main);

fn report(
    status: &service_control_handler::ServiceStatusHandle,
    state: ServiceState,
    accept: ServiceControlAccept,
    wait: Duration,
) {
    let _ = status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: wait,
        process_id: None,
    });
}

fn service_main(_args: Vec<OsString>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_handler = stop.clone();
    let handle: Arc<std::sync::OnceLock<service_control_handler::ServiceStatusHandle>> = Arc::default();
    let handle_in = handle.clone();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            stop_handler.store(true, Ordering::Relaxed);
            // Tell the SCM right away that we heard it (Codex #8); workers
            // stop within a read pass and save if they have new events.
            if let Some(h) = handle_in.get() {
                report(h, ServiceState::StopPending, ServiceControlAccept::empty(), Duration::from_secs(20));
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(status) = service_control_handler::register(NAME, handler) else { return };
    let _ = handle.set(status);
    report(&status, ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, Duration::ZERO);
    run(stop);
    report(&status, ServiceState::Stopped, ServiceControlAccept::empty(), Duration::ZERO);
}

fn install() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: DISPLAY.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments: vec![],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = manager
        .create_service(&info, ServiceAccess::START | ServiceAccess::CHANGE_CONFIG)
        .map_err(|e| e.to_string())?;
    let _ = service.set_description("qfind가 로컬 NTFS 드라이브의 파일 이름 변경을 추적합니다.");
    service.start::<&str>(&[]).map_err(|e| e.to_string())?;
    println!("installed and started");
    Ok(())
}

fn uninstall() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| e.to_string())?;
    let service = manager
        .open_service(NAME, ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS)
        .map_err(|e| e.to_string())?;
    let _ = service.stop();
    for _ in 0..60 {
        match service.query_status() {
            Ok(s) if s.current_state == ServiceState::Stopped => break,
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
    service.delete().map_err(|e| e.to_string())?;
    println!("removed");
    Ok(())
}
