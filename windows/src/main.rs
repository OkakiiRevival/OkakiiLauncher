#![windows_subsystem = "windows"]

use std::{
    env, fs,
    io::{self, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Gdi::*, GdiPlus as gp},
    System::{Diagnostics::ToolHelp::*, LibraryLoader::GetModuleHandleW, Registry::*, Threading::*},
    UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, Shell::SHCreateMemStream, WindowsAndMessaging::*},
};

const SCHEME: &str = "okakiiclient";
// OKAKII_DOMAIN at build time makes a launcher for a test site. It has to be 10 characters, like
// roblox.com and okakii.lol, because it is written over those in the running client (localho.st works).
const DOMAIN: &str = match option_env!("OKAKII_DOMAIN") {
    Some(d) => d,
    None => "okakii.lol",
};
const _: () = assert!(DOMAIN.len() == 10);
// The 2026 client only runs under its real name: RobloxPlayerBeta.dll is Hyperion and it
// checks the host process name, so OkakiiPlayerBeta.exe dies before it even writes a log.
// Both names ship in every client zip, so prefer the real one and fall back to the alias.
const EXE_NAME: &str = "RobloxPlayerBeta.exe";
const EXE_ALIAS: &str = "OkakiiPlayerBeta.exe";
const STUDIO_YEAR: &str = "Studio2026";
const STUDIO_EXE: &str = "RobloxStudioBeta.exe";
// Bump together with OkakiiLauncher.version on the site whenever a new launcher ships.
const LAUNCHER_VERSION: i32 = 28;
const UPDATED_FLAG: &str = "--updated";
// Bump when the site starts serving fixed versions of assets players may already have cached.
const ASSET_CACHE_EPOCH: &str = "1";

const W: i32 = 576;
const H: i32 = 480;
const PANEL: i32 = 396;
const TIMER_MARQUEE: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

struct Ui {
    status: String,
    progress: i32,
    marquee: f32,
    hover_ok: bool,
}

static UI: Mutex<Ui> = Mutex::new(Ui { status: String::new(), progress: -1, marquee: 0.0, hover_ok: false });
static HWND_G: AtomicUsize = AtomicUsize::new(0);
static DPI: AtomicU32 = AtomicU32::new(96);
static LOGO: AtomicUsize = AtomicUsize::new(0);
static WORDMARK: AtomicUsize = AtomicUsize::new(0);
static PRODUCT: Mutex<&str> = Mutex::new("Okakii");

struct Job {
    place: String,
    // In the link: a one-time sign-in ticket. From redeem_ticket on: this player's client session.
    ticket: String,
    year: &'static str,
    // Deep link parameters for one server or a private server.
    server: String,
}

fn http() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        // A test build (OKAKII_TEST_CA=<pem file>) also trusts the local test site's own CA.
        let Some(ca) = option_env!("OKAKII_TEST_CA") else { return ureq::Agent::new() };
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        for cert in CertificateDer::pem_file_iter(ca).into_iter().flatten().flatten() {
            let _ = roots.add(cert);
        }
        let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("tls")
            .with_root_certificates(roots)
            .with_no_client_auth();
        ureq::AgentBuilder::new().tls_config(std::sync::Arc::new(tls)).build()
    })
}

fn okakii_dir() -> PathBuf {
    PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Okakii")
}
fn clients_root() -> PathBuf {
    okakii_dir().join("Clients")
}
fn guard_dir() -> PathBuf {
    okakii_dir().join("AntiCheat")
}
fn launcher_path() -> PathBuf {
    okakii_dir().join("OkakiiLauncher.exe")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn hwnd() -> HWND {
    HWND_G.load(Ordering::Relaxed) as HWND
}
fn sc(v: i32) -> i32 {
    v * DPI.load(Ordering::Relaxed) as i32 / 96
}
fn ticks() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

fn set_status(s: impl Into<String>) {
    UI.lock().unwrap().status = s.into();
    unsafe { InvalidateRect(hwnd(), null(), 0) };
}
fn set_progress(p: i32) {
    UI.lock().unwrap().progress = p;
    unsafe { InvalidateRect(hwnd(), null(), 0) };
}
fn close() {
    unsafe { PostMessageW(hwnd(), WM_CLOSE, 0, 0) };
}
fn message(text: &str, caption: &str, flags: u32) {
    unsafe { MessageBoxW(hwnd(), wide(text).as_ptr(), wide(caption).as_ptr(), flags) };
}
fn error_and_close(text: &str) {
    message(text, "Okakii - Error", MB_OK | MB_ICONERROR);
    close();
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (c as char).to_string(),
            _ => format!("%{c:02X}"),
        })
        .collect()
}

// The link comes from any web page, and its values end up on command lines and in a cookie.
fn parse_link(link: &str) -> Option<Job> {
    let scheme = format!("{SCHEME}://");
    if !link.get(..scheme.len())?.eq_ignore_ascii_case(&scheme) {
        return None;
    }
    let (mut place, mut ticket, mut year, mut server) = (String::new(), String::new(), String::new(), String::new());
    for kv in link.split_once('?')?.1.split('&') {
        let Some((k, v)) = kv.split_once('=') else { continue };
        let v = percent_decode(v.trim_end_matches('/'));
        match k {
            "place" => place = v,
            "ticket" => ticket = v,
            "year" => year = v,
            "gameInstanceId" | "accessCode" | "linkCode" if !v.is_empty() => {
                if v.len() > 64 || !v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
                    return None;
                }
                server.push_str(&format!("&{k}={v}"));
            }
            _ => {}
        }
    }
    let ok_ticket = !ticket.is_empty() && ticket.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '&' | '#'));
    if place.is_empty() || !place.bytes().all(|c| c.is_ascii_digit()) || !ok_ticket {
        return None;
    }
    let year = match year.as_str() { "2017" => "2017", "2018" => "2018", "2020" => "2020", "2021" => "2021", "2023" => "2023", _ => "2026" };
    Some(Job { place, ticket, year, server })
}

// The link only carries a ticket that works once and for a few minutes, so a link left in a browser's
// history or a log signs nobody in.
fn redeem_ticket(ticket: &str) -> Option<String> {
    let response = http().post(&format!("https://auth.{DOMAIN}/v1/authentication-ticket/redeem"))
        .timeout(Duration::from_secs(15))
        .set("Content-Type", "application/json")
        .send_string(&format!("{{\"authenticationTicket\":\"{}\"}}", ticket.replace('\\', "")))
        .ok()?;
    response.all("set-cookie").iter().find_map(|c| session_from_cookie(c))
}

fn session_from_cookie(cookie: &str) -> Option<String> {
    let value = cookie.strip_prefix(".ROBLOSECURITY=")?.split(';').next()?;
    let ok = !value.is_empty() && value.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '&' | '#'));
    ok.then(|| value.to_string())
}

fn get_text(url: &str, timeout: Duration) -> Option<String> {
    let body = http().get(url).timeout(timeout).call().ok()?.into_string().ok()?;
    Some(body.trim().to_string())
}

fn download(url: &str, dest: &Path, show_progress: bool) -> Result<(), Box<dyn std::error::Error>> {
    let resp = http().get(url).call()?;
    let total: u64 = resp.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut reader = resp.into_reader();
    let mut file = io::BufWriter::with_capacity(1 << 20, fs::File::create(dest)?);
    let mut buf = vec![0u8; 1 << 16];
    let (mut got, mut last) = (0u64, u64::MAX);
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        got += n as u64;
        if !show_progress {
            continue;
        }
        let shown = if total > 0 { got * 100 / total } else { got >> 20 };
        if shown != last {
            last = shown;
            if total > 0 {
                set_status(format!("Downloading {} ... {shown}%", PRODUCT.lock().unwrap()));
                set_progress(shown as i32);
            } else {
                set_status(format!("Downloading {} ... {shown} MB", PRODUCT.lock().unwrap()));
            }
        }
    }
    file.flush()?;
    Ok(())
}

fn extract(zip_path: &Path, dest: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut zip = zip::ZipArchive::new(io::BufReader::new(fs::File::open(zip_path)?))?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else { continue };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        io::copy(&mut entry, &mut io::BufWriter::with_capacity(1 << 20, fs::File::create(&out)?))?;
    }
    Ok(())
}

fn pids(exe: &str) -> Vec<u32> {
    let mut found = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut pe) != 0;
        while more {
            let len = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
            if String::from_utf16_lossy(&pe.szExeFile[..len]).eq_ignore_ascii_case(exe) {
                found.push(pe.th32ProcessID);
            }
            more = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    found
}

fn kill_all(exe: &str) {
    for pid in pids(exe) {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 3000);
                CloseHandle(h);
            }
        }
    }
}

fn ensure_existence() {
    let dir = okakii_dir();
    let _ = fs::create_dir_all(&dir);
    let _ = fs::remove_file(dir.join("OkakiiLauncher.old.exe"));
    let launcher = launcher_path();
    let Ok(me) = env::current_exe() else { return };
    let modified = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    if !launcher.exists() || modified(&me) > modified(&launcher) {
        let _ = fs::copy(&me, &launcher);
    }
}

fn reg_set(key: HKEY, name: &str, value: &str) -> bool {
    let data = wide(value);
    let name = if name.is_empty() { None } else { Some(wide(name)) };
    unsafe {
        RegSetValueExW(key, name.as_ref().map_or(null(), |n| n.as_ptr()), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) == 0
    }
}

fn reg_create(path: &str) -> Option<HKEY> {
    let mut key: HKEY = null_mut();
    let rc = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, null(), 0, KEY_WRITE, null(), &mut key, null_mut()) };
    (rc == 0).then_some(key)
}

fn register_protocol() {
    let root = format!(r"Software\Classes\{SCHEME}");
    unsafe {
        let mut existing: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(&root).as_ptr(), 0, KEY_READ, &mut existing) == 0 {
            RegCloseKey(existing);
            return;
        }
        let command = format!("\"{}\" \"%1\"", launcher_path().display());
        let ok = match (reg_create(&root), reg_create(&format!(r"{root}\shell\open\command"))) {
            (Some(k), Some(cmd)) => {
                let ok = reg_set(k, "", "URL:Okakii Protocol") && reg_set(k, "URL Protocol", "") && reg_set(cmd, "", &command);
                RegCloseKey(k);
                RegCloseKey(cmd);
                ok
            }
            (k, cmd) => {
                k.map(|k| RegCloseKey(k));
                cmd.map(|k| RegCloseKey(k));
                false
            }
        };
        if !ok {
            message("Could not register okakiiclient:// protocol.", "Okakii", MB_OK | MB_ICONWARNING);
        }
    }
}

fn remove_old_guard() {
    kill_all("OkakiiAntiCheat.exe");
    let _ = fs::remove_dir_all(okakii_dir().join("Guard"));
}

fn try_self_update() -> bool {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == UPDATED_FLAG) {
        return false;
    }
    let Some(remote) = get_text(&format!("https://{DOMAIN}/download/OkakiiLauncher.version"), Duration::from_secs(5))
        .and_then(|t| t.parse::<i32>().ok())
        .filter(|&v| v > LAUNCHER_VERSION)
    else {
        return false;
    };
    set_status("Updating Okakii ...");
    let launcher = launcher_path();
    let fresh = launcher.with_file_name("OkakiiLauncher.new.exe");
    let old = launcher.with_file_name("OkakiiLauncher.old.exe");
    let swap = || -> io::Result<()> {
        download(&format!("https://{DOMAIN}/download/OkakiiLauncher.exe?v={remote}"), &fresh, false).map_err(|e| io::Error::other(e.to_string()))?;
        let _ = fs::remove_file(&old);
        let moved_old = launcher.exists() && fs::rename(&launcher, &old).is_ok();
        if let Err(e) = fs::rename(&fresh, &launcher) {
            if moved_old && !launcher.exists() {
                let _ = fs::rename(&old, &launcher);
            }
            return Err(e);
        }
        Command::new(&launcher).args(&args).arg(UPDATED_FLAG).spawn().map(|_| ())
    };
    if swap().is_err() {
        let _ = fs::remove_file(&fresh);
        return false;
    }
    true
}

fn version_file(year: &str) -> PathBuf {
    clients_root().join(year).join(".okakii_version")
}

fn resolve_client_exe(year: &str) -> PathBuf {
    // Either install location, real exe name first then the alias.
    for root in [clients_root(), PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Downloads").join("Clients")] {
        for name in [EXE_NAME, EXE_ALIAS] {
            let p = root.join(year).join(name);
            if p.exists() { return p; }
        }
    }
    clients_root().join(year).join(EXE_NAME)
}

fn install_client(year: &str, version: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let product = if year == STUDIO_YEAR { "Okakii Studio" } else { "Okakii" };
    *PRODUCT.lock().unwrap() = product;
    set_status(format!("Downloading {product} ..."));
    set_progress(0);
    fs::create_dir_all(clients_root())?;
    let v = version.map(str::to_string).unwrap_or_else(|| ticks().to_string());
    let url = format!("https://{DOMAIN}/download/OkakiiClient{year}.zip?v={}", percent_encode(&v));
    let tmp = env::temp_dir().join(format!("OkakiiClient{year}.{:x}.zip", ticks()));
    let result = download(&url, &tmp, true).and_then(|_| {
        set_status(format!("Installing {product} ..."));
        set_progress(-1);
        extract(&tmp, &clients_root())
    });
    let _ = fs::remove_file(&tmp);
    result
}

fn clear_stale_asset_cache() {
    let marker = okakii_dir().join(".asset-cache-epoch");
    if fs::read_to_string(&marker).is_ok_and(|s| s.trim() == ASSET_CACHE_EPOCH) {
        return;
    }
    if !pids("OkakiiPlayerBeta.exe").is_empty() || !pids("RobloxPlayerBeta.exe").is_empty() {
        return;
    }
    if let Ok(files) = fs::read_dir(env::temp_dir().join("Roblox").join("http")) {
        for f in files.flatten().filter(|f| f.path().is_file()) {
            let _ = fs::remove_file(f.path());
        }
    }
    let _ = fs::create_dir_all(okakii_dir());
    let _ = fs::write(marker, ASSET_CACHE_EPOCH);
}

fn guard_version() -> Option<String> {
    get_text(&format!("https://{DOMAIN}/download/OkakiiGuard.version?t={}", ticks()), Duration::from_secs(5))
}

fn ensure_guard(remote: Option<String>) {
    let dir = guard_dir();
    let exe = dir.join("OkakiiGuard.exe");
    let ver = dir.join(".version");
    let Some(remote) = remote else { return };
    if exe.exists() && fs::read_to_string(&ver).is_ok_and(|l| l.trim() == remote) {
        return;
    }
    set_status("Updating anti-cheat ...");
    let tmp = dir.join("OkakiiGuard.exe.new");
    let _ = (|| -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(&dir)?;
        download(&format!("https://{DOMAIN}/download/OkakiiGuard.exe?v={}", percent_encode(&remote)), &tmp, false)?;
        kill_all("OkakiiGuard.exe");
        fs::copy(&tmp, &exe)?;
        fs::remove_file(&tmp)?;
        fs::write(&ver, &remote)?;
        Ok(())
    })();
}

// Flag the PC session first: if the guard is deleted or fails to start, the server's heartbeat
// check kicks the player instead of treating them like a mobile/Mac player.
fn start_guard(job: &Job, game_pid: u32, client_dir: &Path) {
    let _ = http().post(&format!("https://www.{DOMAIN}/guard/v1/pc-session"))
        .timeout(Duration::from_secs(5))
        .set("Content-Type", "application/json")
        .set("Cookie", &format!(".ROBLOSECURITY={}", job.ticket))
        .send_string("{}");
    let dir = guard_dir();
    let exe = dir.join("OkakiiGuard.exe");
    if !exe.exists() {
        return;
    }
    let args = format!(
        "--parent {game_pid} --ticket \"{}\" --place {} --year {} --clientdir \"{}\" --launcher {}",
        job.ticket,
        job.place,
        job.year,
        client_dir.display(),
        std::process::id()
    );
    let _ = Command::new(exe).raw_arg(args).creation_flags(CREATE_NO_WINDOW).current_dir(dir).spawn();
}

fn focus_game_window(pid: u32) {
    unsafe extern "system" fn find(h: HWND, lp: LPARAM) -> BOOL {
        let state = &mut *(lp as *mut (u32, HWND));
        let mut owner = 0u32;
        GetWindowThreadProcessId(h, &mut owner);
        if owner == state.0 && IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() {
            state.1 = h;
            return 0;
        }
        1
    }
    for _ in 0..40 {
        let mut state: (u32, HWND) = (pid, null_mut());
        unsafe { EnumWindows(Some(find), &mut state as *mut _ as LPARAM) };
        if !state.1.is_null() {
            unsafe { SetForegroundWindow(state.1) };
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}



// The engine maps a hardcoded subset of Roblox hosts to the client's BaseUrl, but the C++
// PrefetchProtocol carries "https://apis.roblox.com/discovery-api/omni-recommendation" as a
// literal that is NOT in that set. It dials the real Roblox API, gets nothing useful back,
// and the app shell never reaches the join. Rewriting the string inside the live process is
// the only fix that works - patching the .exe or its Hyperion loader DLL makes the process
// abort with 0xC0000409 because Byfron checks its own image.
//
// The patcher itself is the tested PowerShell implementation, embedded here so nothing has
// to be shipped alongside the exe.
const HOST_PATCHER_PS1: &str = "param(
    [string]$Search = 'apis.roblox.com/discovery-api',
    [string]$Replace = 'apis.okakii.lol/discovery-api',
    [int]$StopAfter = 400,
    [int]$RepeatSeconds = 25
)

# Patches a host string in the memory of every live RobloxPlayerBeta process.
#
# The engine maps a hardcoded subset of Roblox hosts to the client's BaseUrl, but the C++
# PrefetchProtocol carries `https://apis.roblox.com/discovery-api/omni-recommendation` as a
# literal, which is NOT in that set - so it goes to the real Roblox API, gets an empty
# response back, and the Home page spins forever.
#
# This patches the running process instead of the binary (patching the .exe
# or its Hyperion loader DLL makes the process abort with 0xC0000409 instead, because
# Byfron checks its own image). Both strings are the same length, so this is an in-place,
# same-length overwrite: no terminator or length table is disturbed. Only this one URL is
# matched: every roblox.com in memory also hits loaded Luau bytecode, whose CorePackages
# then fail to load as \"bytecode corrupted\" (chat, joins and Home broke at random).
#
# The player re-spawns itself after the bootstrapper stage, so every pass targets whatever
# RobloxPlayerBeta processes exist at that moment, and we keep re-patching for a while so a
# later re-spawn is caught too.

$src = @'
using System;
using System.Runtime.InteropServices;
using System.ComponentModel;
using System.Collections.Generic;

public class HostPatcher
{
    [DllImport(\"kernel32.dll\", SetLastError = true)]
    static extern IntPtr OpenProcess(int access, bool inherit, int pid);
    [DllImport(\"kernel32.dll\", SetLastError = true)]
    static extern bool ReadProcessMemory(IntPtr h, IntPtr baseAddr, byte[] buf, int size, out IntPtr read);
    [DllImport(\"kernel32.dll\", SetLastError = true)]
    static extern bool WriteProcessMemory(IntPtr h, IntPtr baseAddr, byte[] buf, int size, out IntPtr written);
    [DllImport(\"kernel32.dll\", SetLastError = true)]
    static extern int VirtualQueryEx(IntPtr h, IntPtr baseAddr, out MEMORY_BASIC_INFORMATION mbi, int len);
    [DllImport(\"kernel32.dll\", SetLastError = true)]
    static extern bool CloseHandle(IntPtr h);

    [StructLayout(LayoutKind.Sequential)]
    public struct MEMORY_BASIC_INFORMATION
    {
        public IntPtr BaseAddress;
        public IntPtr AllocationBase;
        public uint Protect;
        public IntPtr RegionSize;
        public uint State;
        public uint Protect2;
        public uint Type3;
    }

    const int PROCESS_VM_READ = 0x0010;
    const int PROCESS_VM_WRITE = 0x0020;
    const int PROCESS_VM_OPERATION = 0x0008;
    const int PROCESS_QUERY_INFORMATION = 0x0400;
    const uint MEM_COMMIT = 0x1000;

    static bool IsHostChar(byte b)
    {
        return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9') || b == '.' || b == '-' || b == ':';
    }

    public static int Patch(int pid, string search, string replace, int stopAfter)
    {
        if (search.Length != replace.Length) throw new ArgumentException(\"same-length only\");
        var sb = System.Text.Encoding.ASCII.GetBytes(search);
        var rb = System.Text.Encoding.ASCII.GetBytes(replace);
        int patched = 0;

        IntPtr h = OpenProcess(PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_QUERY_INFORMATION, false, pid);
        if (h == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error());
        try
        {
            long address = 0;
            MEMORY_BASIC_INFORMATION mbi = new MEMORY_BASIC_INFORMATION();
            while (address < 0x7FFFFFFFFFFF)
            {
                int res = VirtualQueryEx(h, (IntPtr)address, out mbi, Marshal.SizeOf(typeof(MEMORY_BASIC_INFORMATION)));
                if (res == 0) break;
                long regionStart = address;
                long regionLen = mbi.RegionSize.ToInt64();
                address = regionStart + regionLen;
                if (mbi.State != MEM_COMMIT) continue;
                if ((mbi.Protect & 0xEE) == 0) continue; // NOACCESS / guard
                long len = Math.Min(regionLen, 96L * 1024 * 1024);
                if (len < sb.Length) continue;

                byte[] buf = new byte[len];
                IntPtr got;
                if (!ReadProcessMemory(h, (IntPtr)regionStart, buf, (int)len, out got)) continue;
                int have = got.ToInt32();
                if (have < sb.Length) continue;

                for (int i = 0; i + sb.Length <= have; i++)
                {
                    bool match = true;
                    for (int k = 0; k < sb.Length; k++) { if (buf[i + k] != sb[k]) { match = false; break; } }
                    if (!match) continue;
                    // whole host labels only: apis.roblox.com and the engine's .roblox.com trust suffix
                    // count (both start after a dot), xroblox.com never does
                    if (i > 0 && IsHostChar(buf[i - 1]) && buf[i - 1] != '.') continue;
                    int after = i + sb.Length;
                    if (after < have && IsHostChar(buf[after])) continue;

                    IntPtr w;
                    if (WriteProcessMemory(h, (IntPtr)(regionStart + i), rb, rb.Length, out w) && w.ToInt32() == rb.Length)
                        patched++;
                    if (patched >= stopAfter) return patched;
                }
            }
        }
        finally { CloseHandle(h); }
        return patched;
    }
}
'@
Add-Type -TypeDefinition $src -ReferencedAssemblies System.Runtime.InteropServices

$end = (Get-Date).AddSeconds($RepeatSeconds)
$total = 0
$pass = 0
while ((Get-Date) -lt $end)
{
    $pass++
    $procs = Get-Process -Name RobloxPlayerBeta -ErrorAction SilentlyContinue
    if (-not $procs) { Start-Sleep -Milliseconds 600; continue }
    $any = 0
    foreach ($pr in $procs)
    {
        try
        {
            $n = [HostPatcher]::Patch($pr.Id, $Search, $Replace, $StopAfter)
            $total += $n
            $any += $n
            if ($n -gt 0) { Write-Output (\"pass {0}: pid {1} -> {2} occurrence(s)\" -f $pass, $pr.Id, $n) }
        }
        catch { }
    }
    if ($any -gt 0 -and $pass -ge 2) { Start-Sleep -Milliseconds 700; continue }
    Start-Sleep -Milliseconds 700
}
Write-Output \"total patched: $total over $pass pass(es)\"";

fn run_host_patcher() {
    let tmp = env::temp_dir().join("OkakiiHostPatch.ps1");
    if fs::write(&tmp, HOST_PATCHER_PS1).is_err() {
        return;
    }
    let log = fs::File::create(env::temp_dir().join("OkakiiHostPatch.log")).ok();
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
        &tmp.to_string_lossy(),
        "-Replace",
        &format!("apis.{DOMAIN}/discovery-api"),
    ])
    .creation_flags(0x00000008 | 0x08000000);
    if let Some(f) = log.and_then(|f| f.try_clone().ok().map(|g| (f, g))) {
        cmd.stdout(f.0).stderr(f.1);
    }
    let _ = cmd.spawn();
}

const TELEMETRY_MAX: usize = 512 * 1024;

fn tail_from(path: &Path, from: u64) -> Option<String> {
    let b = fs::read(path).ok()?;
    let start = (from as usize).min(b.len()).max(b.len().saturating_sub(TELEMETRY_MAX));
    let text = String::from_utf8_lossy(&b[start..]).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

fn newest_client_log(since: SystemTime) -> Option<PathBuf> {
    let dir = PathBuf::from(env::var_os("LOCALAPPDATA")?).join("Roblox").join("logs");
    fs::read_dir(dir).ok()?.flatten()
        .filter(|e| { let n = e.file_name().to_string_lossy().to_string(); n.ends_with(".log") && !n.contains("CrashHandler") })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(m, _)| *m >= since)
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

// Only players who chose Consent on the site upload; the server drops anything else anyway.
fn upload_telemetry(job: &Job, since: SystemTime, guard_log_start: u64) {
    let cookie = format!(".ROBLOSECURITY={}", job.ticket);
    let consent = http().get(&format!("https://www.{DOMAIN}/guard/v1/telemetry/consent"))
        .timeout(Duration::from_secs(5))
        .set("Cookie", &cookie)
        .call()
        .ok()
        .and_then(|r| r.into_string().ok())
        .is_some_and(|b| b.contains("\"consent\":true"));
    if !consent {
        return;
    }
    let tmp = env::temp_dir();
    let logs = [
        ("anticheat", tail_from(&tmp.join("OkakiiGuard.log"), guard_log_start)),
        ("patcher", tail_from(&tmp.join("OkakiiHostPatch.log"), 0)),
        ("client", newest_client_log(since).and_then(|p| tail_from(&p, 0))),
    ];
    for (source, text) in logs {
        let Some(text) = text else { continue };
        let _ = http().post(&format!("https://www.{DOMAIN}/guard/v1/telemetry?source={source}&year={}&place={}", job.year, job.place))
            .timeout(Duration::from_secs(20))
            .set("Cookie", &cookie)
            .set("Content-Type", "text/plain; charset=utf-8")
            .send_string(&text);
    }
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

// The 0.712 app never redeems -t: its web calls only carry what is in its own cookie jar
// (a DPAPI-protected Netscape cookie list). Without a session there the site cannot tell
// players apart, so hand the app this player's session the way a browser login would.
fn seed_cookie_jar(ticket: &str) -> bool {
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};
    let expiry = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) + 30 * 86400;
    let jar = format!("#HttpOnly_.{DOMAIN}\tTRUE\t/\tFALSE\t{expiry}\t.ROBLOSECURITY\t{ticket}");
    let input = CRYPT_INTEGER_BLOB { cbData: jar.len() as u32, pbData: jar.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
    if unsafe { CryptProtectData(&input, null(), null(), null(), null(), 0, &mut output) } == 0 {
        return false;
    }
    let sealed = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe { LocalFree(output.pbData as _) };
    let dir = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Roblox").join("LocalStorage");
    fs::create_dir_all(&dir).is_ok()
        && fs::write(
            dir.join(format!("{DOMAIN}_RobloxCookies.dat")),
            format!("{{\"CookiesVersion\":\"1\",\"CookiesData\":\"{}\"}}", base64(&sealed)),
        )
        .is_ok()
}

/// The raw (still escaped) text of each "key":"value" pair in a flat JSON object of strings.
fn flat_json_pairs(s: &str) -> Vec<(String, String)> {
    fn string_at(b: &[u8], mut i: usize) -> Option<(String, usize)> {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        i += 1;
        let start = i;
        while i < b.len() && b[i] != b'"' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        (i < b.len()).then(|| (String::from_utf8_lossy(&b[start..i]).into_owned(), i + 1))
    }
    let b = s.as_bytes();
    let skip_ws = |mut i: usize| { while i < b.len() && (b[i] as char).is_whitespace() { i += 1; } i };
    let mut out = Vec::new();
    let mut i = skip_ws(0);
    if b.get(i) != Some(&b'{') {
        return out;
    }
    i += 1;
    loop {
        i = skip_ws(i);
        let Some((k, n)) = string_at(b, i) else { break };
        i = skip_ws(n);
        if b.get(i) != Some(&b':') {
            break;
        }
        i = skip_ws(i + 1);
        let Some((v, n)) = string_at(b, i) else { break };
        out.push((k, v));
        i = skip_ws(n);
        if b.get(i) == Some(&b',') {
            i += 1;
        } else {
            break;
        }
    }
    out
}

fn json_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let at = body.find(&format!("\"{key}\":"))? + key.len() + 3;
    let rest = body[at..].trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        r.find('"').map(|e| &r[..e])
    } else {
        Some(&rest[..rest.find([',', '}']).unwrap_or(rest.len())])
    }
}

// The 0.712 Lua app keeps its own idea of who is signed in (UserId/Username in its app storage).
// When that says signed out it sits on its Sign In screen and never acts on the --deeplink, even
// though the native side is signed in through the cookie jar: write this player in as well.
// A fresh 0.712 install runs its first launch on built-in flags (the server's set only applies once
// cached), and those send no asset requests: nothing loads. The same flags as a local override fix it.
fn seed_2026_client_settings(client_dir: &Path) {
    let dir = client_dir.join("ClientSettings");
    let _ = fs::create_dir_all(&dir);
    let tmp = dir.join("ClientAppSettings.json.tmp");
    if download(&format!("https://www.{DOMAIN}/okakii-launcher/2026/ClientAppSettings.json"), &tmp, false).is_ok()
        && fs::metadata(&tmp).map(|m| m.len() > 2).unwrap_or(false)
    {
        let _ = fs::rename(&tmp, dir.join("ClientAppSettings.json"));
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn seed_app_storage(ticket: &str) {
    let Some(body) = http().get(&format!("https://users.{DOMAIN}/v1/users/authenticated/app-launch-info"))
        .set("Cookie", &format!(".ROBLOSECURITY={ticket}"))
        .timeout(Duration::from_secs(8))
        .call()
        .ok()
        .and_then(|r| r.into_string().ok())
    else {
        return;
    };
    let (Some(id), Some(name)) = (json_field(&body, "id"), json_field(&body, "name")) else { return };
    if id.parse::<u64>().is_err() {
        return;
    }
    let display = json_field(&body, "displayName").unwrap_or(name);
    let path = PathBuf::from(env::var_os("LOCALAPPDATA").unwrap_or_default())
        .join("Roblox").join("LocalStorage").join(format!("{DOMAIN}_appStorage.json"));
    let mut pairs = flat_json_pairs(&fs::read_to_string(&path).unwrap_or_default());
    // The app's account picker would offer (and fall back to) whoever was signed in before.
    pairs.retain(|(k, _)| k != "PreviousAccountsList");
    // The 0.562 app stays on its loading screen until it also knows these.
    let membership = json_field(&body, "membershipType").unwrap_or("0");
    let under13 = json_field(&body, "isUnder13").unwrap_or("false");
    let country = json_field(&body, "countryCode").unwrap_or("US");
    for (k, v) in [("UserId", id), ("Username", name), ("DisplayName", display), ("CredentialValue", name),
        ("Membership", membership), ("IsUnder13", under13), ("CountryCode", country)] {
        match pairs.iter_mut().find(|(pk, _)| pk == k) {
            Some(p) => p.1 = v.to_string(),
            None => pairs.push((k.to_string(), v.to_string())),
        }
    }
    let json = format!("{{{}}}", pairs.iter().map(|(k, v)| format!("\"{k}\":\"{v}\"")).collect::<Vec<_>>().join(","));
    let _ = fs::write(&path, json);
}

// A 0.712 app still running (it can sit in the tray) takes over the new launch with its old
// sign-in and writes that sign-in back over ours when it exits. Only this client's own exe is closed.
fn close_running_client(exe: &Path) {
    let want = exe.to_string_lossy().to_lowercase();
    for pid in pids(EXE_NAME) {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                continue;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0
                && String::from_utf16_lossy(&buf[..len as usize]).to_lowercase() == want
            {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 3000);
            }
            CloseHandle(h);
        }
    }
}

fn client_args(job: &Job, launchtime: u64) -> String {
    let Job { place, ticket, server, .. } = job;
    if job.year == "2023" {
        return format!("--app --deeplink \"roblox://placeId={place}{server}\"");
    }
    if matches!(job.year, "2017" | "2018" | "2020" | "2021") {
        let join = format!("https://www.{DOMAIN}/Game/PlaceLauncher.ashx?request=RequestGame&placeId={place}&year={}{server}", job.year);
        let auth = format!("https://www.{DOMAIN}/Login/Negotiate.ashx");
        return if job.year == "2017" {
            format!("--play -a \"{auth}\" -t \"{ticket}\" -j \"{join}\" -b 0")
        } else {
            format!("-t \"{ticket}\" --launchtime={launchtime} -j \"{join}\" -b 1795828549420021 --rloc en_us --gloc en_us -a \"{auth}\"")
        };
    }
    let join = format!("https://www.{DOMAIN}/game/PlaceLauncher.ashx?placeid={place}{server}");
    // The 2026 client only enters the join flow when it is handed a deep link; passing
    // -a/-j/-t alone leaves it authenticating and rendering its Home screen, and it never
    // asks for the join script. The full argument set below is the one the binary itself
    // documents (see the placelauncherurl/-b/--rloc/--gloc/--deeplink format string), and
    // --deeplink roblox://experiences/start?placeid=... is what makes Play work.
    format!(
        "-t \"{ticket}\" --launchtime={launchtime} -j \"{join}\" -b 1795828549420021 --rloc en_us --gloc en_us --deeplink \"roblox://experiences/start?placeid={place}{server}&launchtime={launchtime}\" -a \"https://www.{DOMAIN}/Login/Negotiate.ashx\""
    )
}

// The 2023 client (0.562, 32-bit) only takes settings from roblox.com and robloxlabs.com. Its exe is packed,
// so this happens in the running process: once its strings are unpacked, our domain replaces robloxlabs.com
// on that list, and roblox.com in the few URLs that don't follow BaseUrl. "roblox.com" itself stays on the list:
// replacing it makes the client keep its sign-in in the same file as the real Roblox app.
const HOSTS_2023: [(&[u8], usize, usize); 5] = [
    (b"\0robloxlabs.com\0", 1, 14),
    (b"//apis.roblox.com", 7, 10),
    (b"//client-telemetry.roblox.com", 19, 10),
    (b"\0assetdelivery.roblox.com", 15, 10),
    (b"\0assetgame.roblox.com", 11, 10),
];

// Where our domain goes in `data`: (offset, length) of each host found.
fn hosts_2023(data: &[u8]) -> Vec<(usize, usize)> {
    let mut hits = Vec::new();
    for (i, w) in data.iter().enumerate() {
        if *w != 0 && *w != b'/' {
            continue;
        }
        for (text, at, len) in HOSTS_2023 {
            if data[i..].starts_with(text) {
                hits.push((i + at, len));
            }
        }
    }
    hits
}

fn patch_2023_hosts(child: &std::process::Child) -> bool {
    let mut value = DOMAIN.as_bytes().to_vec();
    value.resize(14, 0);
    patch_image(child, |data| hosts_2023(data).into_iter().map(|(at, len)| (at, value[..len].to_vec())).collect(), 14)
}

// The 2021 client checks join scripts with the key it was built with, which leaked with the old source.
// Its exe is packed, so ours replaces it in the running process, and our domain replaces okakii.lol.
const KEY_2048: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA6Ym35An4VwUoOKRK+4LITVG7TeyigmCNb3Er1Rxm2bRzx3o0izomsgEby0ZAhXEnjjmoW/p/+MysDB27E6GT5TdZ2p7rs1azP5ZykKmlMWIezMhT6VCYP+aPRkDgFJQdeUj0+G9jpBaCCFf5rzvnVa1WUfv8Qo9WMYHbTLYYnLuxNqo6e1lcizXJdgaXUUImN+zJkMQnnJ/F0bcYswlXq0+hRNTKVu75pVy0DoRs9lizpbS8u29JIp/+TmX1op41XDQNIbC25OaX4dyTWFm+iln+gBWudMaICET3JSTeFaUFg++XIHSlRSHOqc3LNEdjQir0ciYDecWaiRSYh6cUzwIDAQAB";
const KEY_PREFIX: &[u8] = b"MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA";

fn keys_2021(data: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut hits = Vec::new();
    let mut at = 0;
    while let Some(i) = data[at..].windows(KEY_PREFIX.len()).position(|w| w == KEY_PREFIX).map(|i| i + at) {
        // Same length as ours; line breaks stay where they are.
        let mut ours = KEY_2048.bytes();
        let mut new = Vec::new();
        for &c in &data[i..] {
            if c == b'\r' || c == b'\n' { new.push(c); continue; }
            match ours.next() { Some(o) => new.push(o), None => break }
        }
        if ours.next().is_none() && new != data[i..i + new.len()] {
            hits.push((i, new));
        }
        at = i + 1;
    }
    if DOMAIN.len() == 10 && DOMAIN != "okakii.lol" {
        let mut at = 0;
        while let Some(i) = data[at..].windows(10).position(|w| w == b"okakii.lol").map(|i| i + at) {
            hits.push((i, DOMAIN.as_bytes().to_vec()));
            at = i + 1;
        }
    }
    hits
}

fn patch_2021(child: &std::process::Child) -> bool {
    patch_image(child, keys_2021, KEY_2048.len())
}

// Waits for the packed exe to unpack, then writes each (offset, bytes) that `find` returns into its data.
// Done once a write at least `done_len` long went in and nothing new turned up for 3 seconds.
fn patch_image(child: &std::process::Child, find: impl Fn(&[u8]) -> Vec<(usize, Vec<u8>)>, done_len: usize) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{Diagnostics::Debug::*, Memory::*};
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
    }
    let process = child.as_raw_handle() as HANDLE;
    let started = std::time::Instant::now();
    let mut trusted = None;
    // The strings appear over a few hundred milliseconds, so keep looking for a while after the first.
    while started.elapsed() < Duration::from_secs(30) && trusted.is_none_or(|t: std::time::Instant| t.elapsed() < Duration::from_secs(3)) {
        if unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0 {
            return false;
        }
        let mut at = 0usize;
        while at < 0x1_0000_0000 {
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            if unsafe { VirtualQueryEx(process, at as _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
                break;
            }
            let (base, size) = (info.BaseAddress as usize, info.RegionSize);
            at = base + size;
            // Only the exe's own image, and not its code.
            let data = matches!(info.Protect, PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY);
            if info.State != MEM_COMMIT || info.Type != MEM_IMAGE || !data || size < 0x100000 {
                continue;
            }
            let mut buf = vec![0u8; size];
            let mut got = 0usize;
            unsafe { ReadProcessMemory(process, base as _, buf.as_mut_ptr() as _, size, &mut got) };
            let hits = find(&buf[..got]);
            if hits.is_empty() {
                continue;
            }
            unsafe { NtSuspendProcess(process) };
            for (offset, value) in hits {
                let len = value.len();
                let to = (base + offset) as *mut core::ffi::c_void;
                let mut old = 0;
                unsafe {
                    if VirtualProtectEx(process, to, len, PAGE_READWRITE, &mut old) != 0 {
                        let ok = WriteProcessMemory(process, to, value.as_ptr() as _, len, null_mut()) != 0;
                        VirtualProtectEx(process, to, len, old, &mut old);
                        if ok && len >= done_len {
                            trusted = Some(std::time::Instant::now());
                        }
                    }
                }
            }
            unsafe { NtResumeProcess(process) };
        }
        thread::sleep(Duration::from_millis(5));
    }
    trusted.is_some()
}

fn launch_client(job: &Job, exe: &Path) {
    set_status("");
    let launchtime = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let args = client_args(job, launchtime);
    let client_dir = exe.parent().unwrap_or(Path::new("."));

    close_running_client(exe);
    if !seed_cookie_jar(&job.ticket) {
        return error_and_close("Could not sign the client in.");
    }
    seed_app_storage(&job.ticket);
    if job.year == "2026" {
        // The C++ prefetch URL is a literal apis.roblox.com that the engine's BaseUrl rewrite
        // does not cover, so the app shell never gets past loading.
        run_host_patcher();
        seed_2026_client_settings(client_dir);
    }

    let started = SystemTime::now();
    let guard_log_start = fs::metadata(env::temp_dir().join("OkakiiGuard.log")).map(|m| m.len()).unwrap_or(0);
    let mut child = match Command::new(exe).raw_arg(args).current_dir(client_dir).spawn() {
        Ok(c) => c,
        Err(_) => return error_and_close("Failed to launch the client."),
    };
    let pid = child.id();
    if job.year == "2023" && !patch_2023_hosts(&child) {
        let _ = child.kill();
        return error_and_close("The 2023 client could not be started. Try again.");
    }
    if job.year == "2021" && !patch_2021(&child) {
        let _ = child.kill();
        return error_and_close("The 2021 client could not be started. Try again.");
    }
    start_guard(job, pid, client_dir);
    focus_game_window(pid);
    thread::sleep(Duration::from_millis(800));

    // Stay alive hidden as a watchdog: if the guard is killed while the game runs, relaunch it.
    unsafe { ShowWindowAsync(hwnd(), SW_HIDE) };
    while matches!(child.try_wait(), Ok(None)) {
        if pids("OkakiiGuard.exe").is_empty() {
            ensure_guard(guard_version());
            start_guard(job, pid, client_dir);
        }
        thread::sleep(Duration::from_secs(4));
    }
    upload_telemetry(job, started, guard_log_start);
    close();
}

fn launch(mut job: Job) {
    let client_url = format!("https://{DOMAIN}/download/OkakiiClient{}.version", job.year);
    let client_version = thread::spawn(move || get_text(&client_url, Duration::from_secs(30)));
    let guard_remote = thread::spawn(guard_version);
    if try_self_update() {
        return close();
    }
    let exe = resolve_client_exe(job.year);
    let remote = client_version.join().ok().flatten();
    let local = fs::read_to_string(version_file(job.year)).ok().map(|s| s.trim().to_string());
    if !exe.exists() || (remote.is_some() && local != remote) {
        if let Err(e) = install_client(job.year, remote.as_deref()) {
            return error_and_close(&format!("Error: {e}"));
        }
        if let Some(v) = &remote {
            let _ = fs::write(version_file(job.year), v);
        }
    }
    let exe = resolve_client_exe(job.year);
    if !exe.exists() {
        return error_and_close(&format!("Couldn't install the client.\nExpected:\n{}", exe.display()));
    }
    clear_stale_asset_cache();
    ensure_guard(guard_remote.join().ok().flatten());
    // After the downloads, so a first install never outlives the ticket's few minutes unused.
    let Some(session) = redeem_ticket(&job.ticket) else {
        return error_and_close("This Play link has expired. Press Play on the site again.");
    };
    job.ticket = session;
    launch_client(&job, &exe);
}

// What the downloaded installer does when opened on its own: install the 2026 player and Studio, add their shortcuts.
fn setup() {
    if try_self_update() {
        return close();
    }
    for (year, exe) in [("2026", EXE_NAME), (STUDIO_YEAR, STUDIO_EXE)] {
        let Some(remote) = get_text(&format!("https://{DOMAIN}/download/OkakiiClient{year}.version"), Duration::from_secs(30)) else { continue };
        let local = fs::read_to_string(version_file(year)).ok().map(|s| s.trim().to_string());
        if !clients_root().join(year).join(exe).exists() || local.as_deref() != Some(remote.as_str()) {
            if let Err(e) = install_client(year, Some(&remote)) {
                return error_and_close(&format!("Error: {e}"));
            }
            let _ = fs::write(version_file(year), &remote);
        }
    }
    register_studio_protocols();
    make_shortcuts();
    start_player();
}

// Studio's browser sign-in comes back on okakii-studio-auth:, and pages open it through okakii-studio:.
fn register_studio_protocols() {
    let studio = clients_root().join(STUDIO_YEAR).join(STUDIO_EXE);
    if !studio.exists() {
        return;
    }
    let command = format!("\"{}\" \"%1\"", studio.display());
    for scheme in ["okakii-studio", "okakii-studio-auth"] {
        let root = format!(r"Software\Classes\{scheme}");
        if let (Some(k), Some(cmd)) = (reg_create(&root), reg_create(&format!(r"{root}\shell\open\command"))) {
            reg_set(k, "", &format!("URL:{scheme}"));
            reg_set(k, "URL Protocol", "");
            reg_set(cmd, "", &command);
            unsafe {
                RegCloseKey(k);
                RegCloseKey(cmd);
            }
        }
    }
}

fn make_shortcuts() {
    let dir = okakii_dir();
    for (name, bytes) in [("okakii.ico", &include_bytes!("../../assets/okakii.ico")[..]), ("okakii-studio.ico", &include_bytes!("../../assets/okakii-studio.ico")[..])] {
        let _ = fs::write(dir.join(name), bytes);
    }
    let studio = clients_root().join(STUDIO_YEAR).join(STUDIO_EXE);
    let q = |p: &Path| p.display().to_string().replace('\'', "''");
    let script = r#"$s = New-Object -ComObject WScript.Shell
foreach ($d in [Environment]::GetFolderPath('Desktop'), (Join-Path ([Environment]::GetFolderPath('Programs')) 'Okakii')) {
  New-Item -ItemType Directory -Force $d | Out-Null
  $l = $s.CreateShortcut("$d\Okakii Player.lnk"); $l.TargetPath = 'LAUNCHER'; $l.Arguments = '--player'; $l.IconLocation = 'DIR\okakii.ico'; $l.Save()
  if (Test-Path 'STUDIO') { $l = $s.CreateShortcut("$d\Okakii Studio.lnk"); $l.TargetPath = 'STUDIO'; $l.WorkingDirectory = 'SDIR'; $l.IconLocation = 'DIR\okakii-studio.ico'; $l.Save() }
}
"#
    .replace("LAUNCHER", &q(&launcher_path()))
    .replace("SDIR", &q(studio.parent().unwrap_or(Path::new("."))))
    .replace("STUDIO", &q(&studio))
    .replace("DIR", &q(&dir));
    let tmp = env::temp_dir().join("OkakiiShortcuts.ps1");
    if fs::write(&tmp, script).is_ok() {
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File", &tmp.to_string_lossy()])
            .creation_flags(0x08000000)
            .status();
        let _ = fs::remove_file(&tmp);
    }
}

// The "Okakii Player" shortcut: the 2026 app on its own home screen, signed in from the last Play.
fn open_player() {
    if resolve_client_exe("2026").exists() { start_player() } else { setup() }
}

fn start_player() {
    let exe = resolve_client_exe("2026");
    if !exe.exists() {
        return error_and_close(&format!("Couldn't install the client.
Expected:
{}", exe.display()));
    }
    set_status("");
    run_host_patcher();
    let dir = exe.parent().unwrap_or(Path::new("."));
    seed_2026_client_settings(dir);
    if Command::new(&exe).arg("--app").current_dir(dir).spawn().is_err() {
        return error_and_close("Failed to launch the client.");
    }
    thread::sleep(Duration::from_millis(800));
    close();
}

fn load_logo() {
    unsafe {
        let mut token = 0usize;
        let input = gp::GdiplusStartupInput { GdiplusVersion: 1, DebugEventCallback: 0, SuppressBackgroundThread: 0, SuppressExternalCodecs: 0 };
        if gp::GdiplusStartup(&mut token, &input, null_mut()) != gp::Ok {
            return;
        }
        for (png, slot) in [(&include_bytes!("../../assets/mark.png")[..], &LOGO), (&include_bytes!("../../assets/wordmark.png")[..], &WORDMARK)] {
            let stream = SHCreateMemStream(png.as_ptr(), png.len() as u32);
            let mut bmp: *mut gp::GpBitmap = null_mut();
            if !stream.is_null() && gp::GdipCreateBitmapFromStream(stream, &mut bmp) == gp::Ok {
                slot.store(bmp as usize, Ordering::Relaxed);
            }
        }
    }
}

fn font(px: i32, weight: i32, face: &str) -> HFONT {
    unsafe { CreateFontW(-sc(px), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET.into(), 0, 0, CLEARTYPE_QUALITY.into(), 0, wide(face).as_ptr()) }
}

fn ok_button() -> RECT {
    RECT { left: sc(W - 96), top: sc(PANEL + 22), right: sc(W - 30), bottom: sc(PANEL + 58) }
}

fn draw_text(dc: HDC, text: &str, mut r: RECT, f: HFONT, color: COLORREF) {
    // An empty Vec's dangling pointer crashes DrawTextW in user32 (v23).
    if text.is_empty() {
        unsafe { DeleteObject(f) };
        return;
    }
    unsafe {
        let old = SelectObject(dc, f);
        SetTextColor(dc, color);
        let t: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(dc, t.as_ptr(), t.len() as i32, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(dc, old);
        DeleteObject(f);
    }
}

fn fill(dc: HDC, r: RECT, color: COLORREF) {
    unsafe {
        let b = CreateSolidBrush(color);
        FillRect(dc, &r, b);
        DeleteObject(b);
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

const BG: COLORREF = rgb(25, 27, 29);
const TEXT: COLORREF = rgb(247, 247, 248);

// Draws an image fitted into a box of `size` around (cx, cy), turned by `angle` degrees.
unsafe fn draw_image(dc: HDC, slot: &AtomicUsize, cx: f32, cy: f32, size: f32, angle: f32) {
    let img = slot.load(Ordering::Relaxed) as *mut gp::GpImage;
    if img.is_null() {
        return;
    }
    let (mut iw, mut ih) = (0u32, 0u32);
    gp::GdipGetImageWidth(img, &mut iw);
    gp::GdipGetImageHeight(img, &mut ih);
    let k = size / iw.max(ih).max(1) as f32;
    let (lw, lh) = (iw as f32 * k, ih as f32 * k);
    let mut g: *mut gp::GpGraphics = null_mut();
    if gp::GdipCreateFromHDC(dc, &mut g) != gp::Ok {
        return;
    }
    gp::GdipSetInterpolationMode(g, gp::InterpolationModeHighQualityBicubic);
    gp::GdipSetPixelOffsetMode(g, gp::PixelOffsetModeHighQuality);
    gp::GdipRotateWorldTransform(g, angle, gp::MatrixOrderAppend);
    gp::GdipTranslateWorldTransform(g, cx, cy, gp::MatrixOrderAppend);
    gp::GdipDrawImageRect(g, img, -lw / 2.0, -lh / 2.0, lw, lh);
    gp::GdipDeleteGraphics(g);
}

// Laid out like Roblox's 2026 installer: blue panel with the turning mark, a hairline progress bar, dark footer.
fn paint(dc: HDC, w: i32, h: i32) {
    let ui = UI.lock().unwrap();
    unsafe {
        let panel = sc(PANEL);
        fill(dc, RECT { left: 0, top: 0, right: w, bottom: panel }, rgb(51, 95, 255));
        fill(dc, RECT { left: 0, top: panel, right: w, bottom: h }, BG);
        SetBkMode(dc, TRANSPARENT as i32);

        draw_image(dc, &LOGO, w as f32 / 2.0, panel as f32 / 2.0, sc(250) as f32, 0.0);
        let bar = RECT { left: 0, top: panel, right: w, bottom: panel + sc(4) };
        fill(dc, bar, rgb(57, 59, 61));
        let (x0, x1) = if ui.progress >= 0 {
            (0, w * ui.progress.min(100) / 100)
        } else {
            let x = (w as f32 * ui.marquee) as i32;
            (x.max(0), (x + w * 28 / 100).min(w))
        };
        if x1 > x0 {
            fill(dc, RECT { left: x0, top: bar.top, right: x1, bottom: bar.bottom }, TEXT);
        }

        let foot = panel + sc(4);
        draw_image(dc, &WORDMARK, sc(30 + 50) as f32, ((foot + h) / 2) as f32, sc(100) as f32, 0.0);
        let b = ok_button();
        let brush = CreateSolidBrush(if ui.hover_ok { rgb(78, 80, 83) } else { rgb(57, 59, 61) });
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        RoundRect(dc, b.left, b.top, b.right + 1, b.bottom + 1, sc(8), sc(8));
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(brush);
        draw_text(dc, "Cancel", b, font(15, 400, "Segoe UI"), TEXT);
    }
}

fn in_ok(lp: LPARAM) -> bool {
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    let b = ok_button();
    x >= b.left && x < b.right && y >= b.top && y < b.bottom
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            let mem = CreateCompatibleDC(dc);
            let bmp = CreateCompatibleBitmap(dc, rc.right, rc.bottom);
            let old = SelectObject(mem, bmp);
            paint(mem, rc.right, rc.bottom);
            BitBlt(dc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, old);
            DeleteObject(bmp);
            DeleteDC(mem);
            EndPaint(h, &ps);
            return 0;
        }
        WM_TIMER if wp == TIMER_MARQUEE => {
            let mut ui = UI.lock().unwrap();
            {
                if ui.progress < 0 {
                    ui.marquee += 0.012;
                    if ui.marquee > 1.0 {
                        ui.marquee = -0.28;
                    }
                }
                InvalidateRect(h, null(), 0);
            }
            return 0;
        }
        WM_KEYDOWN => {
            let key = wp as u16;
            if key == VK_ESCAPE {
                DestroyWindow(h);
            }
            return 0;
        }
        WM_LBUTTONDOWN => {
            if !in_ok(lp) {
                ReleaseCapture();
                SendMessageW(h, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            if in_ok(lp) {
                DestroyWindow(h);
            }
            return 0;
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let over = msg == WM_MOUSEMOVE && in_ok(lp);
            let mut ui = UI.lock().unwrap();
            if ui.hover_ok != over {
                ui.hover_ok = over;
                InvalidateRect(h, null(), 0);
            }
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            if msg == WM_MOUSEMOVE {
                TrackMouseEvent(&mut tme);
            }
            return 0;
        }
        WM_SETCURSOR if UI.lock().unwrap().hover_ok => {
            SetCursor(LoadCursorW(null_mut(), IDC_HAND));
            return 1;
        }
        WM_DPICHANGED => {
            DPI.store((wp & 0xFFFF) as u32, Ordering::Relaxed);
            let r = &*(lp as *const RECT);
            SetWindowPos(h, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let preview = args.iter().any(|a| a == "--preview");
    let player = args.iter().any(|a| a == "--player");
    let job = if preview { None } else { args.first().and_then(|a| parse_link(a)) };

    if !preview {
        ensure_existence();
        register_protocol();
    }
    UI.lock().unwrap().status = "Connecting to Okakii ...".into();
    load_logo();

    unsafe {
        let instance = GetModuleHandleW(null());
        let class = wide("OkakiiLauncher");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let h = CreateWindowExW(WS_EX_APPWINDOW, class.as_ptr(), wide("Okakii").as_ptr(), WS_POPUP, 0, 0, W, H, null_mut(), null_mut(), instance, null());
        if h.is_null() {
            return;
        }
        HWND_G.store(h as usize, Ordering::Relaxed);
        DPI.store(GetDpiForWindow(h).max(96), Ordering::Relaxed);
        let (w, ht) = (sc(W), sc(H));
        SetWindowPos(h, null_mut(), (GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - ht) / 2, w, ht, SWP_NOZORDER);

        let logo = LOGO.load(Ordering::Relaxed) as *mut gp::GpBitmap;
        let mut icon: HICON = null_mut();
        if !logo.is_null() && gp::GdipCreateHICONFromBitmap(logo, &mut icon) == gp::Ok {
            SendMessageW(h, WM_SETICON, ICON_BIG as usize, icon as isize);
            SendMessageW(h, WM_SETICON, ICON_SMALL as usize, icon as isize);
        }

        ShowWindow(h, SW_SHOWNORMAL);
        SetForegroundWindow(h);
        SetTimer(h, TIMER_MARQUEE, 16, None);

        if !preview {
            thread::spawn(remove_old_guard);
            match job {
                Some(job) => drop(thread::spawn(move || launch(job))),
                None if player => drop(thread::spawn(open_player)),
                None => drop(thread::spawn(setup)),
            }
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_the_2021_key_keeping_line_breaks() {
        let old: String = KEY_2048.chars().rev().collect::<String>().replacen(&KEY_2048[..10], "", 0);
        let mut text = KEY_PREFIX.to_vec();
        text.extend(old.bytes().skip(KEY_PREFIX.len()).take(20));
        text.push(b'\n');
        text.extend(old.bytes().skip(KEY_PREFIX.len() + 20).take(KEY_2048.len() - KEY_PREFIX.len() - 20));
        let data = [b"xx".as_slice(), &text, b"\0rest"].concat();
        let hits = keys_2021(&data);
        assert_eq!(hits.len(), 1);
        let (at, new) = &hits[0];
        assert_eq!((*at, new.len()), (2, KEY_2048.len() + 1));
        assert_eq!(new[KEY_PREFIX.len() + 20], b'\n');
        assert_eq!(new.iter().filter(|c| **c != b'\n').copied().collect::<Vec<_>>(), KEY_2048.as_bytes());
        assert!(keys_2021(&[b"xx".as_slice(), &new, b"\0"].concat()).is_empty());
    }

    #[test]
    fn app_storage_pairs_round_trip() {
        let p = flat_json_pairs(r#"{"UserId":"-1", "Stats":"{\"a\":1}","Username":""}"#);
        assert_eq!(p, vec![("UserId".into(), "-1".into()), ("Stats".into(), r#"{\"a\":1}"#.into()), ("Username".into(), "".into())]);
        assert!(flat_json_pairs("").is_empty());
        let body = r#"{"id":29,"name":"maplefrost_08","displayName":"maple"}"#;
        assert_eq!((json_field(body, "id"), json_field(body, "name"), json_field(body, "displayName")), (Some("29"), Some("maplefrost_08"), Some("maple")));
    }

    #[test]
    fn parses_play_link() {
        let j = parse_link("okakiiclient://join?place=1818&ticket=abc%7C123&year=2023/").unwrap();
        assert_eq!((j.place.as_str(), j.ticket.as_str(), j.year), ("1818", "abc|123", "2023"));
        assert_eq!(client_args(&j, 5), "--app --deeplink \"roblox://placeId=1818\"");
        assert_eq!(parse_link("OKAKIICLIENT://x?place=1&ticket=t&year=2018").unwrap().year, "2018");
        assert_eq!(parse_link("okakiiclient://x?place=1&ticket=t&year=1999").unwrap().year, "2026");
        let j = parse_link("okakiiclient://join?place=1818&ticket=t&linkCode=ab-1&year=2026").unwrap();
        assert!(client_args(&j, 5).contains("experiences/start?placeid=1818&linkCode=ab-1&launchtime=5"));
    }

    #[test]
    fn finds_the_2023_hosts() {
        let data = b"x\0robloxlabs.com\0roblox.com\0\0assetgame.roblox.com\0https://apis.roblox.com/discovery-api/\0www.roblox.com\0";
        let mut found: Vec<_> = hosts_2023(data).iter().map(|&(at, len)| String::from_utf8_lossy(&data[at..at + len]).into_owned()).collect();
        found.sort();
        assert_eq!(found, ["roblox.com", "roblox.com", "robloxlabs.com"]);
        assert_eq!(hosts_2023(data)[1].0, 39);
    }

    #[test]
    fn reads_the_session_cookie() {
        assert_eq!(session_from_cookie(".ROBLOSECURITY=abc_1; path=/; httponly").as_deref(), Some("abc_1"));
        assert!(session_from_cookie("rbx_accounts=abc; path=/").is_none());
        assert!(session_from_cookie(".ROBLOSECURITY=a\" -x; path=/").is_none());
    }

    #[test]
    fn rejects_injection() {
        assert!(parse_link("okakiiclient://join?place=1&ticket=a%22%20-evil").is_none());
        assert!(parse_link("okakiiclient://join?place=1&ticket=a%26x%3D1").is_none());
        assert!(parse_link("okakiiclient://join?place=1%20x&ticket=t").is_none());
        assert!(parse_link("https://join?place=1&ticket=t").is_none());
        assert!(parse_link("okakiiclient://join?place=1&ticket=t&linkCode=a%22%20-x").is_none());
        assert!(parse_link("okakiiclient://join").is_none());
    }

    #[test]
    fn percent_roundtrip() {
        assert_eq!(percent_decode("a%2Fb%zz%4"), "a/b%zz%4");
        assert_eq!(percent_encode("1.0 +x"), "1.0%20%2Bx");
    }
}



#[cfg(test)]
mod base64_tests {
    #[test]
    fn base64_matches_rfc4648() {
        for (input, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(super::base64(input.as_bytes()), want);
        }
    }
}
