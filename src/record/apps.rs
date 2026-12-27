//! Los programas que van en su propia pista de audio: Discord y el reproductor de música.
//!
//! Windows deja capturar lo que suena en un programa entero (con los procesos que abrió), no una parte: de un navegador sale
//! todo junto, así que la música de una página va con el resto del escritorio.

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

/// Nombres de sus exe, sin ".exe" y en minúsculas.
const DISCORD: &[&str] = &["discord", "discordptb", "discordcanary", "vesktop"];
const MUSIC: &[&str] = &[
    "spotify", "applemusic", "itunes", "tidal", "deezer", "qobuz", "amazon music", "youtube music", "cider", "foobar2000", "musicbee", "aimp",
    "winamp",
];

/// Cada cuánto se mira si se abrió o se cerró alguno (100 ns).
const EVERY: i64 = 20_000_000;

/// Un proceso abierto.
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    /// El nombre del exe ("Discord.exe").
    pub exe: String,
}

/// Todos los procesos abiertos (~1,5 ms).
pub fn processes() -> Vec<Process> {
    let mut all = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return all };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            all.push(Process { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..n]) });
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    all
}

/// Un programa encontrado: el proceso del que cuelgan los demás.
struct App {
    pid: u32,
    handle: HANDLE,
}

impl App {
    fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

#[derive(Default)]
pub struct Apps {
    discord: Option<App>,
    music: Option<App>,
    /// El juego de la última vez.
    game: Option<u32>,
    next: i64,
}

impl Apps {
    pub fn discord(&self) -> Option<u32> {
        self.discord.as_ref().map(|a| a.pid)
    }

    pub fn music(&self) -> Option<u32> {
        self.music.as_ref().map(|a| a.pid)
    }

    /// Mira qué hay abierto (cada `EVERY`, y enseguida si cambió el juego).
    pub fn poll(&mut self, game: Option<u32>, now: i64) {
        if now < self.next && game == self.game {
            return;
        }
        self.next = now + EVERY;
        if game != self.game {
            *self = Self { game, next: self.next, ..Self::default() };
        }
        self.discord.take_if(|a| !a.alive());
        self.music.take_if(|a| !a.alive());
        if self.discord.is_none() || self.music.is_none() {
            let all = processes();
            let find = |names| find(&all, names, game);
            self.discord = self.discord.take().or_else(|| find(DISCORD));
            self.music = self.music.take().or_else(|| find(MUSIC));
        }
    }
}

/// El primer programa abierto con uno de esos nombres.
fn find(all: &[Process], names: &[&str], game: Option<u32>) -> Option<App> {
    let named = |p: &Process| names.contains(&p.exe.to_lowercase().trim_end_matches(".exe"));
    let parent = |p: &Process| all.iter().find(|q| q.pid == p.parent && q.pid != p.pid);
    #[cfg(feature = "devtools")]
    let named = |p: &Process| named(p) && super::sounds::root().is_none_or(|r| p.parent == r);
    // De qué procesos cuelga el juego: si lo abrió ese programa, capturarlo traería también el juego.
    let mut above = Vec::new();
    let mut at = all.iter().find(|p| Some(p.pid) == game);
    while let Some(p) = at.filter(|p| !above.contains(&p.pid)) {
        above.push(p.pid);
        at = parent(p);
    }
    all.iter()
        // El de más arriba: los otros con el mismo nombre los abrió él.
        .filter(|p| named(p) && !above.contains(&p.pid) && !parent(p).is_some_and(named))
        .find_map(|p| {
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, p.pid) }.ok()?;
            Some(App { pid: p.pid, handle })
        })
}
