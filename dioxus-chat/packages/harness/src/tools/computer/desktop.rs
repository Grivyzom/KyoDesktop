//! Acceso a ventanas, controles, ratón y teclado de Windows.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const MAX_ELEMENTS: usize = 600;
const MAX_VISITED: usize = 6_000;
const READ_TIME: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: isize,
    pub title: String,
    pub pid: u32,
    /// Nombre del ejecutable en minúsculas, sin `.exe`.
    pub app: String,
}

fn hwnd(id: isize) -> HWND {
    HWND(id as *mut _)
}

fn pid_of(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

fn title_of(window: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(window, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn class_of(window: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(window, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn app_of(pid: u32) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let named = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        named.ok()?;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
    let name = path.rsplit('\\').next()?;
    Some(name.strip_suffix(".exe").unwrap_or(name).to_string())
}

unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
    (*(list.0 as *mut Vec<HWND>)).push(window);
    true.into()
}

fn top_level() -> Vec<HWND> {
    let mut all: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut all as *mut _ as isize)) };
    all.retain(|w| unsafe { IsWindowVisible(*w) }.as_bool());
    all
}

/// Identifica una ventana. `None` si ya no existe o no se sabe de qué programa es.
pub fn window(id: isize) -> Option<Window> {
    let handle = hwnd(id);
    if !unsafe { IsWindow(Some(handle)) }.as_bool() {
        return None;
    }
    let mut pid = pid_of(handle);
    let mut app = app_of(pid)?;
    // Las apps de la Tienda comparten marco: el programa real está en una ventana hija.
    if app == "applicationframehost" {
        let mut children: Vec<HWND> = Vec::new();
        let _ = unsafe { EnumChildWindows(Some(handle), Some(collect), LPARAM(&mut children as *mut _ as isize)) };
        pid = children.into_iter().map(pid_of).find(|p| *p != pid)?;
        app = app_of(pid)?;
    }
    Some(Window { id, title: title_of(handle), pid, app })
}

pub fn windows() -> Vec<Window> {
    top_level()
        .into_iter()
        .filter(|w| !title_of(*w).is_empty() && class_of(*w) != "Progman")
        .filter(|w| {
            let mut r = RECT::default();
            unsafe { IsIconic(*w).as_bool() || (GetWindowRect(*w, &mut r).is_ok() && r.right > r.left && r.bottom > r.top) }
        })
        .filter_map(|w| window(w.0 as isize))
        .collect()
}

/// Instante de la última pulsación o movimiento de ratón.
pub fn last_input() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let _ = unsafe { GetLastInputInfo(&mut info) };
    info.dwTime
}

#[derive(Clone, Debug)]
pub struct Reading {
    pub text: String,
    /// Nombre de cada elemento numerado.
    pub labels: Vec<String>,
}

type Job = Box<dyn FnOnce(&mut Worker) + Send>;

/// Los objetos de automatización no pueden cambiar de hilo, así que viven en uno propio.
pub struct Desktop(mpsc::Sender<Job>);

impl Desktop {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                // Coordenadas reales aunque haya pantallas con distinta escala.
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            let mut worker = Worker { automation: None, elements: HashMap::new(), current: None };
            while let Ok(job) = rx.recv() {
                job(&mut worker);
            }
        });
        Self(tx)
    }

    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Worker) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        const STOPPED: &str = "El control del equipo dejó de responder";
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |w| {
            // Se canceló mientras esperaba su turno: no se hace.
            if !tx.is_closed() {
                let _ = tx.send(work(w));
            }
        });
        self.0.send(job).map_err(|_| STOPPED)?;
        rx.await.map_err(|_| STOPPED)?
    }
}

pub struct Worker {
    automation: Option<IUIAutomation>,
    elements: HashMap<usize, IUIAutomationElement>,
    /// Ventana de la última lectura.
    current: Option<Window>,
}

fn failed(e: windows::core::Error) -> String {
    format!("Windows no permitió la acción: {}", e.message())
}

impl Worker {
    fn automation(&mut self) -> Result<IUIAutomation, String> {
        if self.automation.is_none() {
            let created: IUIAutomation =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.map_err(failed)?;
            self.automation = Some(created);
        }
        self.automation.clone().ok_or_else(|| "Sin acceso a la automatización de Windows".into())
    }

    pub fn read(&mut self, target: Window) -> Result<Reading, String> {
        self.elements.clear();
        self.current = None;
        if unsafe { IsIconic(hwnd(target.id)) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd(target.id), SW_RESTORE) };
            std::thread::sleep(Duration::from_millis(400));
        }
        let automation = self.automation()?;
        let mut reader = Reader {
            walker: unsafe { automation.ControlViewWalker() }.map_err(failed)?,
            cache: unsafe { automation.CreateCacheRequest() }.map_err(failed)?,
            out: String::new(),
            labels: Vec::new(),
            elements: HashMap::new(),
            visited: 0,
            until: Instant::now() + READ_TIME,
            cut: false,
        };
        for property in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_LocalizedControlTypePropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
        ] {
            unsafe { reader.cache.AddProperty(property) }.map_err(failed)?;
        }
        unsafe { reader.cache.AddPattern(UIA_ValuePatternId) }.map_err(failed)?;
        // Los menús y listas desplegables son ventanas aparte, sin título, del mismo programa.
        let owner = pid_of(hwnd(target.id));
        let popups = top_level().into_iter().filter(|w| {
            w.0 as isize != target.id && pid_of(*w) == owner && title_of(*w).is_empty() && owner == target.pid
        });
        for handle in std::iter::once(hwnd(target.id)).chain(popups) {
            if let Ok(root) = unsafe { automation.ElementFromHandleBuildCache(handle, &reader.cache) } {
                reader.walk(&root, 0);
            }
        }
        if reader.cut {
            reader.out.push_str("[Hay más elementos de los que caben; desplázate o abre la parte que interese]\n");
        }
        self.elements = reader.elements;
        self.current = Some(target);
        Ok(Reading { text: reader.out, labels: reader.labels })
    }

    fn element(&self, n: usize) -> Result<IUIAutomationElement, String> {
        self.elements.get(&n).cloned().ok_or_else(|| "Ese número no está en la última lectura; usa computer_read".into())
    }

    /// La ventana leída sigue siendo del mismo programa y está delante.
    fn bring_to_front(&self, expected: &Window) -> Result<HWND, String> {
        let current = self.current.as_ref().filter(|w| w.id == expected.id && w.pid == expected.pid);
        let target = current.ok_or("Lee antes la ventana con computer_read")?;
        if window(target.id).is_none_or(|w| w.pid != target.pid) {
            return Err("La ventana ya no está abierta".into());
        }
        let handle = hwnd(target.id);
        for attempt in 0..6 {
            if self.in_front(expected) {
                return Ok(handle);
            }
            unsafe {
                if IsIconic(handle).as_bool() {
                    let _ = ShowWindow(handle, SW_RESTORE);
                }
                // Windows no deja cambiar de ventana a un programa en segundo plano, salvo que comparta la
                // entrada con el que está delante o se acabe de pulsar Alt.
                let front = GetWindowThreadProcessId(GetForegroundWindow(), None);
                let own = GetCurrentThreadId();
                let shared = attempt % 3 == 1 && front != own && AttachThreadInput(own, front, true).as_bool();
                if attempt % 3 == 2 {
                    let _ = send(&[key(VK_MENU, false), key(VK_MENU, true)]);
                }
                let _ = SetForegroundWindow(handle);
                if shared {
                    let _ = AttachThreadInput(own, front, false);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if self.in_front(expected) {
            return Ok(handle);
        }
        Err("No se pudo poner la ventana delante; pide al usuario que la abra".into())
    }

    /// Delante está la ventana o un cuadro de diálogo o menú del mismo programa.
    fn in_front(&self, expected: &Window) -> bool {
        let front = unsafe { GetForegroundWindow() };
        front.0 as isize == expected.id || (!front.is_invalid() && pid_of(front) == expected.pid)
    }

    pub fn click(&mut self, expected: &Window, n: usize, button: Button) -> Result<(), String> {
        let element = self.element(n)?;
        self.bring_to_front(expected)?;
        unsafe {
            if let Ok(scroll) = element.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) {
                let _ = scroll.ScrollIntoView();
                std::thread::sleep(Duration::from_millis(100));
            }
            let area = element.CurrentBoundingRectangle().map_err(|_| "Ese elemento ya no existe; usa computer_read")?;
            if area.right <= area.left || area.bottom <= area.top {
                return Err("Ese elemento no está visible".into());
            }
            let mut at = POINT::default();
            if !element.GetClickablePoint(&mut at).is_ok_and(|ok| ok.as_bool()) {
                at = POINT { x: (area.left + area.right) / 2, y: (area.top + area.bottom) / 2 };
            }
            // Nunca se pulsa otro programa que esté encima, y menos los permisos de Kyo.
            let under = GetAncestor(WindowFromPoint(at), GA_ROOT);
            let owner = pid_of(hwnd(expected.id));
            if under.0 as isize != expected.id && pid_of(under) != owner && pid_of(under) != expected.pid {
                return Err("Otra ventana tapa ese elemento".into());
            }
            let (down, up) = match button {
                Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            };
            // Mover y pulsar van juntos: si el usuario mueve el ratón a la vez, no se cuela en medio.
            let mut inputs = vec![move_to(at)];
            for _ in 0..if button == Button::Double { 2 } else { 1 } {
                inputs.extend([mouse(down, 0), mouse(up, 0)]);
            }
            send(&inputs)?;
        }
        Ok(())
    }

    pub fn focus(&mut self, expected: &Window, n: usize) -> Result<(), String> {
        let element = self.element(n)?;
        if unsafe { element.CurrentIsPassword() }.is_ok_and(|p| p.as_bool()) {
            return Err(PASSWORD.into());
        }
        self.bring_to_front(expected)?;
        if unsafe { element.SetFocus() }.is_err() {
            self.click(expected, n, Button::Left)?;
        }
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    /// Escribe un trozo en el control que tenga el foco.
    pub fn type_text(&mut self, expected: &Window, text: &str) -> Result<(), String> {
        self.ready_for_keys(expected)?;
        let mut inputs = Vec::new();
        for c in text.chars().filter(|c| *c != '\r') {
            match c {
                '\n' => inputs.extend([key(VK_RETURN, false), key(VK_RETURN, true)]),
                '\t' => inputs.extend([key(VK_TAB, false), key(VK_TAB, true)]),
                c => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        inputs.extend([unicode(*unit, false), unicode(*unit, true)]);
                    }
                }
            }
        }
        unsafe { send(&inputs) }?;
        std::thread::sleep(Duration::from_millis(30));
        if self.in_front(expected) {
            return Ok(());
        }
        Err("La ventana dejó de estar delante mientras se escribía: puede faltar texto o haber ido a otro programa. \
             Compruébalo con computer_read y avisa al usuario"
            .into())
    }

    pub fn press(&mut self, expected: &Window, combo: &Combo) -> Result<(), String> {
        self.ready_for_keys(expected)?;
        let all: Vec<VIRTUAL_KEY> = combo.modifiers.iter().copied().chain([combo.key]).collect();
        let down = all.iter().map(|k| key(*k, false));
        let up = all.iter().rev().map(|k| key(*k, true));
        let inputs: Vec<INPUT> = down.chain(up).collect();
        unsafe { send(&inputs) }
    }

    fn ready_for_keys(&mut self, expected: &Window) -> Result<(), String> {
        self.bring_to_front(expected)?;
        let focused = unsafe { self.automation()?.GetFocusedElement() };
        if focused.is_ok_and(|f| unsafe { f.CurrentIsPassword() }.is_ok_and(|p| p.as_bool())) {
            return Err(PASSWORD.into());
        }
        Ok(())
    }

    pub fn scroll(&mut self, expected: &Window, n: Option<usize>, up: bool) -> Result<(), String> {
        self.bring_to_front(expected)?;
        let mut area = RECT::default();
        unsafe {
            match n {
                Some(n) => area = self.element(n)?.CurrentBoundingRectangle().map_err(failed)?,
                None => GetWindowRect(hwnd(expected.id), &mut area).map_err(failed)?,
            }
            let center = POINT { x: (area.left + area.right) / 2, y: (area.top + area.bottom) / 2 };
            let step = WHEEL_DELTA as i32 * 5;
            send(&[move_to(center), mouse(MOUSEEVENTF_WHEEL, if up { step } else { -step })])
        }
    }
}

const PASSWORD: &str = "Es un campo de contraseña: pide al usuario que la escriba él";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Left,
    Right,
    Double,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Combo {
    modifiers: Vec<VIRTUAL_KEY>,
    key: VIRTUAL_KEY,
}

impl Combo {
    /// P. ej. `ctrl+shift+s`, `enter`, `alt+f4`. No admite las que salen de la ventana.
    pub fn parse(text: &str) -> Result<Self, String> {
        let lower = text.trim().to_lowercase();
        let mut parts: Vec<&str> = lower.split('+').map(str::trim).collect();
        let last = parts.pop().unwrap_or_default();
        let mut modifiers = Vec::new();
        for part in parts {
            modifiers.push(match part {
                "ctrl" | "control" => VK_CONTROL,
                "shift" | "mayús" => VK_SHIFT,
                "alt" => VK_MENU,
                _ => return Err(format!("Tecla no admitida: «{part}»")),
            });
        }
        let named = match last {
            "enter" | "intro" => Some(VK_RETURN),
            "tab" => Some(VK_TAB),
            "escape" | "esc" => Some(VK_ESCAPE),
            "backspace" => Some(VK_BACK),
            "delete" | "supr" => Some(VK_DELETE),
            "space" | "espacio" => Some(VK_SPACE),
            "home" => Some(VK_HOME),
            "end" => Some(VK_END),
            "pageup" => Some(VK_PRIOR),
            "pagedown" => Some(VK_NEXT),
            "up" => Some(VK_UP),
            "down" => Some(VK_DOWN),
            "left" => Some(VK_LEFT),
            "right" => Some(VK_RIGHT),
            _ => None,
        };
        let function = last.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()).filter(|n| (1..=12).contains(n));
        let single = last.chars().next().filter(|c| last.len() == 1 && c.is_ascii_alphanumeric());
        let key = named
            .or(function.map(|n| VIRTUAL_KEY(VK_F1.0 + n - 1)))
            .or(single.map(|c| VIRTUAL_KEY(c.to_ascii_uppercase() as u16)))
            .ok_or_else(|| format!("Tecla no admitida: «{text}»"))?;
        let (alt, ctrl) = (modifiers.contains(&VK_MENU), modifiers.contains(&VK_CONTROL));
        if (alt && [VK_TAB, VK_ESCAPE].contains(&key)) || (ctrl && key == VK_ESCAPE) {
            return Err("Esa combinación cambia de ventana; usa computer_read con la ventana que quieras".into());
        }
        Ok(Self { modifiers, key })
    }

    pub fn is_enter(&self) -> bool {
        self.key == VK_RETURN
    }
}

fn keyboard(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let extended = [VK_DELETE, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT].contains(&vk);
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(vk, 0, flags)
}

fn unicode(unit: u16, up: bool) -> INPUT {
    let flags = if up { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP } else { KEYEVENTF_UNICODE };
    keyboard(VIRTUAL_KEY(0), unit, flags)
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

/// Movimiento a un punto en píxeles, contando todas las pantallas.
unsafe fn move_to(at: POINT) -> INPUT {
    let metric = |index| i64::from(GetSystemMetrics(index));
    let scale = |at: i32, start: i64, size: i64| {
        // Al centro del píxel, para que el redondeo no lleve al de al lado.
        (((i64::from(at) - start) * 65536 + 32768) / size.max(1)) as i32
    };
    let mut input = mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, 0);
    input.Anonymous.mi.dx = scale(at.x, metric(SM_XVIRTUALSCREEN), metric(SM_CXVIRTUALSCREEN));
    input.Anonymous.mi.dy = scale(at.y, metric(SM_YVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
    input
}

unsafe fn send(inputs: &[INPUT]) -> Result<(), String> {
    let sent = SendInput(inputs, std::mem::size_of::<INPUT>() as i32) as usize;
    if sent == inputs.len() {
        return Ok(());
    }
    #[cfg(test)]
    println!("SendInput: {sent} de {}, {:?}, delante {:?}", inputs.len(), windows::core::Error::from_win32(), front());
    Err("Windows bloqueó la entrada: quizá ese programa se ejecuta como administrador".into())
}

struct Reader {
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
    out: String,
    labels: Vec<String>,
    elements: HashMap<usize, IUIAutomationElement>,
    visited: usize,
    until: Instant,
    cut: bool,
}

fn short(text: &str, max: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        return clean;
    }
    clean.chars().take(max).collect::<String>() + "…"
}

impl Reader {
    fn walk(&mut self, element: &IUIAutomationElement, depth: usize) {
        self.visited += 1;
        if self.labels.len() >= MAX_ELEMENTS || self.visited > MAX_VISITED || Instant::now() > self.until || depth > 60 {
            self.cut = true;
            return;
        }
        unsafe {
            if depth > 0 && element.CachedIsOffscreen().is_ok_and(|o| o.as_bool()) {
                return;
            }
            let shown = self.describe(element, depth);
            let mut child = self.walker.GetFirstChildElementBuildCache(element, &self.cache).ok();
            while let Some(c) = child {
                self.walk(&c, if shown { depth + 1 } else { depth.max(1) });
                if self.cut {
                    return;
                }
                child = self.walker.GetNextSiblingElementBuildCache(&c, &self.cache).ok();
            }
        }
    }

    /// Los contenedores sin nombre no se muestran.
    unsafe fn describe(&mut self, element: &IUIAutomationElement, depth: usize) -> bool {
        let kind = element.CachedControlType().unwrap_or_default();
        let name = short(&element.CachedName().map(|n| n.to_string()).unwrap_or_default(), 200);
        let containers = [UIA_PaneControlTypeId, UIA_GroupControlTypeId, UIA_CustomControlTypeId, UIA_WindowControlTypeId];
        let noise = [UIA_ThumbControlTypeId, UIA_SeparatorControlTypeId, UIA_ScrollBarControlTypeId];
        if noise.contains(&kind) || (name.is_empty() && (containers.contains(&kind) || kind == UIA_TextControlTypeId)) {
            return false;
        }
        let mut line = element.CachedLocalizedControlType().map(|t| t.to_string()).unwrap_or_default();
        line.push_str(&format!(" «{name}»"));
        if element.CachedIsPassword().is_ok_and(|p| p.as_bool()) {
            line.push_str(" (contraseña: la escribe el usuario)");
        } else {
            let value = element
                .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|p| p.CachedValue())
                .map(|v| v.to_string())
                .unwrap_or_default();
            let limit = if [UIA_EditControlTypeId, UIA_DocumentControlTypeId].contains(&kind) { 4_000 } else { 200 };
            let value = short(&value, limit);
            if !value.is_empty() && value != name {
                line.push_str(&format!(" = {value}"));
            }
        }
        let is = |property| element.GetCachedPropertyValue(property).ok();
        if kind == UIA_CheckBoxControlTypeId {
            let on = is(UIA_ToggleToggleStatePropertyId).and_then(|v| i32::try_from(&v).ok()) == Some(1);
            line.push_str(if on { " (marcado)" } else { " (sin marcar)" });
        }
        if is(UIA_SelectionItemIsSelectedPropertyId).and_then(|v| bool::try_from(&v).ok()) == Some(true) {
            line.push_str(" (seleccionado)");
        }
        if element.CachedHasKeyboardFocus().is_ok_and(|f| f.as_bool()) {
            line.push_str(" (con el foco)");
        }
        if element.CachedIsEnabled().is_ok_and(|e| !e.as_bool()) {
            line.push_str(" (desactivado)");
        }
        self.labels.push(name);
        let n = self.labels.len();
        self.elements.insert(n, element.clone());
        self.out.push_str(&format!("{}[{n}] {line}\n", "  ".repeat(depth.min(12))));
        true
    }
}

#[cfg(test)]
pub fn front() -> Option<Window> {
    window(unsafe { GetForegroundWindow() }.0 as isize)
}
