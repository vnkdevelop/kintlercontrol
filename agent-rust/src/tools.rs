use crate::{
    identity::Config,
    transfer::{Transfers, digest},
};
use agent_desktop_core::Deadline;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    ptr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use sysinfo::{Disks, Networks, Pid, System};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND, RECT},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Gdi::*,
    },
    System::{JobObjects::*, Threading::*},
    UI::{Shell::IsUserAnAdmin, WindowsAndMessaging::*},
};
use winreg::{RegKey, enums::*};

pub fn admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}
pub fn metadata(config: &Config, system: &mut System) -> Value {
    system.refresh_cpu_usage();
    system.refresh_memory();
    json!({"name":config.name,"platform":"Windows","user":std::env::var("USERNAME").unwrap_or_default(),"admin":admin(),"version":concat!(env!("CARGO_PKG_VERSION"),"-rust"),"tools":config.tools,"telemetry":{"cpu_percent":system.global_cpu_usage(),"ram_total":system.total_memory(),"ram_percent":100.0*(system.used_memory() as f64)/(system.total_memory().max(1) as f64),"uptime":System::uptime()}})
}

fn process_created(pid: u32) -> Option<f64> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let (mut created, mut exit, mut kernel, mut user): (
            FILETIME,
            FILETIME,
            FILETIME,
            FILETIME,
        ) = std::mem::zeroed();
        let ok = GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);
        if ok == 0 {
            None
        } else {
            Some(
                (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64) as f64
                    / 10000000.0
                    - 11644473600.0,
            )
        }
    }
}

unsafe extern "system" fn application_window(handle: HWND, data: isize) -> i32 {
    unsafe {
        if handle == GetShellWindow()
            || IsWindowVisible(handle) == 0
            || GetWindowTextLengthW(handle) <= 0
        {
            return 1;
        }
        let style = GetWindowLongW(handle, GWL_EXSTYLE) as u32;
        if style & WS_EX_TOOLWINDOW != 0
            || (!GetWindow(handle, GW_OWNER).is_null() && style & WS_EX_APPWINDOW == 0)
        {
            return 1;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            handle,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0
        {
            return 1;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(handle, &mut pid);
        if pid > 4 {
            (*(data as *mut BTreeSet<u32>)).insert(pid);
        }
        1
    }
}

fn application_pids() -> Result<BTreeSet<u32>> {
    let mut pids = BTreeSet::new();
    if unsafe {
        EnumWindows(
            Some(application_window),
            (&mut pids as *mut BTreeSet<u32>) as isize,
        )
    } == 0
    {
        bail!("Open application windows could not be listed");
    }
    Ok(pids)
}

fn same_application(current: &sysinfo::Process, parent: &sysinfo::Process) -> bool {
    match (current.exe(), parent.exe()) {
        (Some(current), Some(parent)) => {
            current.to_string_lossy().to_lowercase() == parent.to_string_lossy().to_lowercase()
        }
        _ => current
            .name()
            .to_string_lossy()
            .eq_ignore_ascii_case(&parent.name().to_string_lossy()),
    }
}

fn application_root(pid: u32, system: &System, excluded: &BTreeSet<u32>) -> u32 {
    let mut current = pid;
    let mut visited = BTreeSet::new();
    while visited.insert(current) {
        let Some(process) = system.process(Pid::from_u32(current)) else {
            break;
        };
        let Some(parent) = process.parent() else {
            break;
        };
        let parent_pid = parent.as_u32();
        if parent_pid <= 4 || excluded.contains(&parent_pid) {
            break;
        }
        let Some(parent_process) = system.process(parent) else {
            break;
        };
        if !same_application(process, parent_process) {
            break;
        }
        current = parent_pid;
    }
    current
}

fn processes(args: &Value) -> Result<Value> {
    let applications_only = match args.get("applications_only") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| anyhow!("applications_only must be a boolean"))?,
    };
    let pids = if applications_only {
        Some(application_pids()?)
    } else {
        None
    };
    let mut system = System::new_all();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_all();
    let limit = args["limit"].as_u64().unwrap_or(100);
    if !(1..=500).contains(&limit) {
        bail!("Invalid process limit");
    }
    let mut excluded = BTreeSet::from([std::process::id()]);
    if let Some(parent) = system
        .process(Pid::from_u32(std::process::id()))
        .and_then(|p| p.parent())
    {
        excluded.insert(parent.as_u32());
    }
    let roots = pids.as_ref().map(|pids| {
        pids.iter()
            .filter(|pid| !excluded.contains(*pid))
            .map(|pid| {
                let root = application_root(*pid, &system, &excluded);
                if !excluded.contains(&root) && process_created(root).is_some() {
                    root
                } else {
                    *pid
                }
            })
            .collect::<BTreeSet<_>>()
    });
    let mut values = system.processes().iter().filter_map(|(pid, p)| {
        if roots.as_ref().is_some_and(|roots| !roots.contains(&pid.as_u32())) {
            return None;
        }
        let created = process_created(pid.as_u32());
        if applications_only && created.is_none() {
            return None;
        }
        let mut row = json!({"pid":pid.as_u32(),"name":p.name().to_string_lossy(),"user":p.user_id().map(|u|format!("{u:?}")).unwrap_or_default(),"ram":p.memory(),"cpu":p.cpu_usage(),"created":created.unwrap_or(p.start_time() as f64)});
        if applications_only {
            row["is_application"] = json!(true);
        }
        Some(row)
    }).collect::<Vec<_>>();
    let sort = args["sort"].as_str().unwrap_or("ram");
    if !["ram", "cpu", "pid"].contains(&sort) {
        bail!("Invalid process sort");
    }
    values.sort_by(|a, b| {
        let order = a[sort]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&b[sort].as_f64().unwrap_or(0.0));
        if sort == "pid" {
            order
        } else {
            order.reverse()
        }
    });
    values.truncate(limit as usize);
    Ok(json!({"ok":true,"processes":values,"applications_only":applications_only}))
}

fn kill(args: &Value) -> Result<Value> {
    let pid = args["pid"]
        .as_u64()
        .filter(|v| *v <= u32::MAX as u64)
        .ok_or_else(|| anyhow!("Invalid PID"))? as u32;
    let system = System::new_all();
    let parent = system
        .process(Pid::from_u32(std::process::id()))
        .and_then(|p| p.parent())
        .map(|p| p.as_u32())
        .unwrap_or(0);
    if pid <= 4 || pid == std::process::id() || pid == parent {
        bail!("Protected PID");
    }
    let created = args["created"]
        .as_f64()
        .ok_or_else(|| anyhow!("Process creation time is required"))?;
    if (process_created(pid).ok_or_else(|| anyhow!("Process unavailable"))? - created).abs() > 0.01
    {
        bail!("PID has been reused");
    }
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | 0x00100000, 0, pid);
        if handle.is_null() {
            bail!("Process access denied");
        }
        let ok = TerminateProcess(handle, 1);
        if ok != 0 {
            WaitForSingleObject(handle, 3000);
        }
        CloseHandle(handle);
        if ok == 0 {
            bail!("Process termination failed");
        }
    }
    Ok(json!({"ok":true,"pid":pid}))
}

fn sysinfo() -> Value {
    let mut system = System::new();
    system.refresh_cpu_all();
    system.refresh_memory();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_cpu_usage();
    system.refresh_memory();
    let disks=Disks::new_with_refreshed_list().iter().map(|d|json!({"device":d.name().to_string_lossy(),"mountpoint":d.mount_point().to_string_lossy(),"total":d.total_space(),"free":d.available_space()})).collect::<Vec<_>>();
    let network=Networks::new_with_refreshed_list().iter().map(|(name,data)|json!({"name":name,"mac":data.mac_address().to_string(),"addresses":data.ip_networks().iter().map(|v|v.to_string()).collect::<Vec<_>>()})).collect::<Vec<_>>();
    let mut gpu = Vec::new();
    if let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
    ) {
        for child in key.enum_keys().flatten() {
            if child.chars().all(|c| c.is_ascii_digit())
                && let Ok(adapter) = key.open_subkey(child)
                && let Ok(name) = adapter.get_value::<String, _>("DriverDesc")
            {
                gpu.push(json!({"name":name}));
            }
        }
    }
    json!({"ok":true,"hostname":System::host_name().unwrap_or_default(),"platform":System::long_os_version().unwrap_or("Windows".into()),"user":std::env::var("USERNAME").unwrap_or_default(),"admin":admin(),"cpu_count":system.cpus().len(),"ram_total":system.total_memory(),"ram_percent":100.0*system.used_memory() as f64/system.total_memory().max(1) as f64,"uptime":System::uptime(),"cpu_percent":system.global_cpu_usage(),"disks":disks,"network":network,"gpu":{"available":!gpu.is_empty(),"provider":"windows-display-class","devices":gpu,"metrics_available":false}})
}

unsafe extern "system" fn monitor_callback(
    _: HMONITOR,
    _: HDC,
    rect: *mut RECT,
    data: isize,
) -> i32 {
    unsafe {
        (*(data as *mut Vec<RECT>)).push(*rect);
    }
    1
}
fn screenshot(args: &Value, root: &Path) -> Result<Value> {
    agent_desktop_windows::ensure_hosted_library_mta_and_dpi()?;
    let index = args["monitor"].as_u64().unwrap_or(1) as usize;
    let mut monitors = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(monitor_callback),
            &mut monitors as *mut Vec<RECT> as isize,
        );
    }
    let rect = if index == 0 {
        RECT {
            left: unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
            top: unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
            right: unsafe {
                GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN)
            },
            bottom: unsafe {
                GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN)
            },
        }
    } else {
        *monitors
            .get(index - 1)
            .ok_or_else(|| anyhow!("Monitor not found or no interactive desktop"))?
    };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width <= 0 || height <= 0 || width as u64 * height as u64 > 64000000 {
        bail!("Invalid desktop dimensions");
    }
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    unsafe {
        let screen = GetDC(ptr::null_mut());
        if screen.is_null() {
            bail!("No interactive desktop");
        }
        let memory = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = ptr::null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        if bitmap.is_null() || memory.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap);
            }
            if !memory.is_null() {
                DeleteDC(memory);
            }
            ReleaseDC(ptr::null_mut(), screen);
            bail!("Desktop capture unavailable");
        }
        let old = SelectObject(memory, bitmap);
        let ok = BitBlt(
            memory,
            0,
            0,
            width,
            height,
            screen,
            rect.left,
            rect.top,
            SRCCOPY | CAPTUREBLT,
        );
        if ok != 0 {
            for pixel in
                std::slice::from_raw_parts(bits as *const u8, width as usize * height as usize * 4)
                    .as_chunks::<4>()
                    .0
            {
                rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        SelectObject(memory, old);
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(ptr::null_mut(), screen);
        if ok == 0 {
            bail!("Screen capture failed");
        }
    }
    let name = format!(
        "screenshot-{}.png",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let path = root.join(&name);
    let file = fs::File::create(&path)?;
    let mut encoder = png::Encoder::new(file, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(
        json!({"ok":true,"path":name,"size":fs::metadata(&path)?.len(),"sha256":digest(&path)?,"width":width,"height":height,"left":rect.left,"top":rect.top}),
    )
}

struct Job(usize);
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0 as _);
        }
    }
}
fn job(pid: u32) -> Result<Job> {
    unsafe {
        let handle = CreateJobObjectW(ptr::null(), ptr::null());
        if handle.is_null() {
            bail!("Cannot create process job");
        }
        let job = Job(handle as usize);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const _ as _,
            std::mem::size_of_val(&info) as u32,
        ) == 0
        {
            bail!("Cannot configure process job");
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            bail!("Cannot contain subprocess");
        }
        let ok = AssignProcessToJobObject(handle, process);
        CloseHandle(process);
        if ok == 0 {
            bail!("Cannot contain subprocess in Windows job");
        }
        Ok(job)
    }
}

async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: &str,
    envelope: Value,
    sender: mpsc::Sender<Value>,
    bytes: Arc<std::sync::atomic::AtomicUsize>,
) -> Result<()> {
    let mut buffer = [0; 4096];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        if bytes.fetch_add(count, std::sync::atomic::Ordering::Relaxed) + count > 2 * 1024 * 1024 {
            bail!("Output limit reached");
        }
        let data = match std::str::from_utf8(&buffer[..count]) {
            Ok(text) => text.to_string(),
            Err(_) => encoding_rs::IBM866.decode(&buffer[..count]).0.into_owned(),
        };
        let mut event = envelope.clone();
        event["type"] = json!("output");
        event["stream"] = json!(stream);
        event["data"] = json!(data);
        sender
            .send(event)
            .await
            .map_err(|_| anyhow!("Connection closed"))?;
    }
    Ok(())
}

async fn process(
    argv: Vec<String>,
    cwd: PathBuf,
    envelope: Value,
    sender: mpsc::Sender<Value>,
    cancel: CancellationToken,
) -> Result<Value> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x08000200)
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let contained = job(child
        .id()
        .ok_or_else(|| anyhow!("Subprocess PID unavailable"))?)?;
    let bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let out = tokio::spawn(pump(
        child.stdout.take().unwrap(),
        "stdout",
        envelope.clone(),
        sender.clone(),
        bytes.clone(),
    ));
    let err = tokio::spawn(pump(
        child.stderr.take().unwrap(),
        "stderr",
        envelope,
        sender,
        bytes,
    ));
    let result = tokio::select! {_ = cancel.cancelled()=>Err(anyhow!("Command cancelled")), result=async {tokio::try_join!(async{out.await??;Ok::<(),anyhow::Error>(())},async{err.await??;Ok::<(),anyhow::Error>(())})?;let status=child.wait().await?;Ok(json!({"ok":status.success(),"exit_code":status.code()}))}=>result};
    drop(contained);
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

fn text(args: &Value, key: &str) -> Result<String> {
    let value = args[key].as_str().unwrap_or("");
    if value.is_empty() || value.len() > 32768 || value.contains('\0') {
        bail!("Invalid {key}");
    }
    Ok(value.to_string())
}

static DESKTOP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn desktop_process(
    tool: &str,
    args: Value,
    config: &Config,
    envelope: &Value,
    cancel: CancellationToken,
) -> Result<Value> {
    let _permit = tokio::select! {
        _ = cancel.cancelled() => bail!("Command cancelled"),
        permit = DESKTOP_LOCK.lock() => permit,
    };
    let (action, params, headed) = if tool == "open" {
        if args
            .as_object()
            .is_none_or(|v| v.keys().any(|k| k != "app" && k != "arguments"))
        {
            bail!("Invalid open arguments");
        }
        ("launch".to_string(), args, true)
    } else {
        if args.as_object().is_none_or(|v| {
            v.keys()
                .any(|k| !["action", "params", "headed"].contains(&k.as_str()))
        }) {
            bail!("Invalid desktop arguments");
        }
        let action = text(&args, "action")?;
        if action == "launch" {
            bail!("Use open with open permission to launch applications");
        }
        let headed = args
            .get("headed")
            .map_or(Some(false), Value::as_bool)
            .ok_or_else(|| anyhow!("Invalid headed flag"))?;
        (
            action,
            args.get("params").cloned().unwrap_or_else(|| json!({})),
            headed,
        )
    };
    let session = envelope["session_id"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing session"))?;
    let state = PathBuf::from(
        std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| anyhow!("Interactive user profile is unavailable"))?,
    )
    .join("KintlerControl/desktop")
    .join(&config.node);
    let timeout = envelope["timeout_ms"].as_u64().unwrap_or(60000);
    let input = serde_json::to_vec(
        &json!({"action":action,"params":params,"headed":headed,"session":session,"timeout_ms":timeout}),
    )?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--desktop-worker")
        .env("AGENT_DESKTOP_HOME", state)
        .env_remove("AGENT_DESKTOP_SESSION")
        .env_remove("AGENT_DESKTOP_AGENT_ID")
        .current_dir(&config.root)
        .creation_flags(0x08000000)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let contained = if tool == "open" {
        None
    } else {
        Some(job(child
            .id()
            .ok_or_else(|| anyhow!("Worker PID unavailable"))?)?)
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow!("Command cancelled; inspect application state before retry")),
        result = async {
            let mut stdin=child.stdin.take().ok_or_else(||anyhow!("Worker input unavailable"))?;
            stdin.write_all(&input).await?;
            drop(stdin);
            let mut output=Vec::new();
            child.stdout.take().ok_or_else(||anyhow!("Worker output unavailable"))?.take(crate::desktop::MAX_RESULT as u64+1).read_to_end(&mut output).await?;
            if output.len()>crate::desktop::MAX_RESULT {bail!("Desktop output limit reached; inspect state before retry");}
            let status=child.wait().await?;
            if !status.success() {bail!("Desktop worker failed; inspect state before retry");}
            let value:Value=serde_json::from_slice(&output)?;
            if !value.is_object() || !value["ok"].is_boolean() {bail!("Invalid desktop response");}
            Ok(value)
        } => result,
    };
    drop(contained);
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

pub async fn execute(
    tool: String,
    args: Value,
    config: Arc<Config>,
    transfers: Arc<Mutex<Transfers>>,
    envelope: Value,
    sender: mpsc::Sender<Value>,
    cancel: CancellationToken,
) -> Result<Value> {
    if !config.tools.contains(&tool) {
        bail!("Tool disabled by device owner");
    }
    if tool == "open" && args.get("list").is_some() {
        if args.as_object().is_none_or(|value| {
            value.len() != 1 || value.get("list").and_then(Value::as_bool) != Some(true)
        }) {
            bail!("Invalid open arguments");
        }
        return Ok(json!({
            "ok": true,
            "applications": crate::applications::list_installed(Deadline::standard()?)?,
            "applications_listed": true
        }));
    }
    if tool == "open" || tool == "desktop" {
        return desktop_process(&tool, args, &config, &envelope, cancel).await;
    }
    if tool == "shell" {
        let shell = args["shell"].as_str().unwrap_or("cmd");
        let value = text(&args, "command")?;
        let argv = match shell {
            "cmd" => vec![
                "cmd.exe".into(),
                "/d".into(),
                "/s".into(),
                "/c".into(),
                value,
            ],
            "powershell" => vec![
                "powershell.exe".into(),
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                value,
            ],
            _ => bail!("This Windows agent supports cmd and powershell"),
        };
        let cwd = std::path::Path::new(args["cwd"].as_str().unwrap_or("."));
        if cwd.is_absolute()
            || cwd.components().any(|p| {
                matches!(
                    p,
                    std::path::Component::ParentDir | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("cwd must stay in workspace");
        }
        let cwd = fs::canonicalize(config.root.join(cwd))?;
        if !cwd.starts_with(&config.root) {
            bail!("cwd outside workspace");
        }
        return process(argv, cwd, envelope, sender, cancel).await;
    }
    if ["registry", "services", "tasks"].contains(&tool.as_str()) {
        let op = args["operation"].as_str().unwrap_or("list");
        if !["list", "status", "query"].contains(&op) && !admin() {
            bail!("Administrator privileges required");
        }
        let argv = match tool.as_str() {
            "registry" => {
                let key = text(&args, "key")?;
                if !["HKLM\\", "HKCU\\", "HKCR\\", "HKU\\", "HKCC\\"]
                    .iter()
                    .any(|v| key.starts_with(v))
                {
                    bail!("Local registry key required");
                }
                if op == "query" {
                    let mut argv = vec!["reg.exe".into(), "query".into(), key];
                    if args["name"].as_str().is_some_and(|v| !v.is_empty()) {
                        argv.extend(["/v".into(), text(&args, "name")?]);
                    }
                    argv
                } else if op == "set" {
                    let kind = args["value_type"].as_str().unwrap_or("REG_SZ");
                    if ![
                        "REG_SZ",
                        "REG_EXPAND_SZ",
                        "REG_DWORD",
                        "REG_QWORD",
                        "REG_MULTI_SZ",
                        "REG_BINARY",
                    ]
                    .contains(&kind)
                    {
                        bail!("Invalid registry value type");
                    }
                    vec![
                        "reg.exe".into(),
                        "add".into(),
                        key,
                        "/v".into(),
                        text(&args, "name")?,
                        "/t".into(),
                        kind.into(),
                        "/d".into(),
                        args["value"].as_str().unwrap_or("").into(),
                        "/f".into(),
                    ]
                } else {
                    bail!("Invalid registry operation");
                }
            }
            "services" => {
                if op == "list" {
                    vec![
                        "sc.exe".into(),
                        "query".into(),
                        "type=".into(),
                        "service".into(),
                        "state=".into(),
                        "all".into(),
                    ]
                } else if ["status", "start", "stop"].contains(&op) {
                    vec![
                        "sc.exe".into(),
                        if op == "status" {
                            "query".into()
                        } else {
                            op.into()
                        },
                        text(&args, "name")?,
                    ]
                } else {
                    bail!("Unsupported Windows service operation");
                }
            }
            _ => {
                if op == "list" {
                    vec![
                        "schtasks.exe".into(),
                        "/Query".into(),
                        "/FO".into(),
                        "CSV".into(),
                        "/V".into(),
                    ]
                } else if op == "create" {
                    vec![
                        "schtasks.exe".into(),
                        "/Create".into(),
                        "/TN".into(),
                        text(&args, "name")?,
                        "/TR".into(),
                        text(&args, "command")?,
                        "/SC".into(),
                        "ONLOGON".into(),
                    ]
                } else {
                    bail!("Invalid task operation");
                }
            }
        };
        return process(argv, config.root.clone(), envelope, sender, cancel).await;
    }
    let owner = envelope["session_id"].as_str().unwrap_or("").to_string();
    tokio::task::spawn_blocking(move || match tool.as_str() {
        "sysinfo" => Ok(sysinfo()),
        "ps" => processes(&args),
        "kill" => kill(&args),
        "screenshot" => screenshot(&args, &config.root),
        "upload" => transfers
            .lock()
            .map_err(|_| anyhow!("File state unavailable"))?
            .upload(&args, &owner),
        "download" => transfers
            .lock()
            .map_err(|_| anyhow!("File state unavailable"))?
            .download(&args),
        _ => Err(anyhow!("Unknown tool")),
    })
    .await?
}

#[cfg(test)]
mod process_tests {
    use super::*;

    #[test]
    fn application_windows_exclude_hidden_tool_owned_and_cloaked_windows() {
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe { DestroyWindow(self.0) };
            }
        }
        let wide = |value: &str| value.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let class = wide("STATIC");
        let title = wide("Kintler process filter fixture");
        let window = Window(unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        });
        assert!(!window.0.is_null());
        let selected = || {
            let mut pids = BTreeSet::new();
            unsafe { application_window(window.0, (&mut pids as *mut BTreeSet<u32>) as isize) };
            pids.contains(&std::process::id())
        };
        assert!(!selected());
        unsafe { ShowWindow(window.0, SW_SHOWNOACTIVATE) };
        assert!(selected());
        unsafe { ShowWindow(window.0, SW_MINIMIZE) };
        assert!(selected());
        unsafe { SetWindowLongW(window.0, GWL_EXSTYLE, WS_EX_TOOLWINDOW as i32) };
        assert!(!selected());
        unsafe {
            SetWindowLongW(window.0, GWL_EXSTYLE, 0);
            SetWindowLongPtrW(window.0, GWLP_HWNDPARENT, GetDesktopWindow() as isize);
        }
        assert!(!selected());
        unsafe { SetWindowLongW(window.0, GWL_EXSTYLE, WS_EX_APPWINDOW as i32) };
        assert!(selected());
        let cloak = 1u32;
        let status = unsafe {
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                window.0,
                windows_sys::Win32::Graphics::Dwm::DWMWA_CLOAK as u32,
                (&cloak as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if status == 0 {
            assert!(!selected());
        }
    }

    #[test]
    fn application_filter_requires_boolean() {
        assert!(processes(&json!({"applications_only":"true"})).is_err());
    }
}
