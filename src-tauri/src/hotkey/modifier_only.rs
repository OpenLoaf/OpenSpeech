// Modifier-only 与（未来的）double-tap 绑定的事件驱动实现。
//
// 为什么存在：
//   `tauri-plugin-global-shortcut` 只接受"修饰键 + 主键"的组合，对 `Fn` 单按 /
//   `Ctrl + Win` 按住 这类纯修饰键绑定直接 return Err。Handy 的同名 reject：
//   src-tauri/src/shortcut/tauri_impl.rs:54。
//
// 实现要点：
//   - 在启动时 spawn 一个线程跑 `rdev::listen`（阻塞 API），订阅全局
//     `KeyPress` / `KeyRelease`。依赖 `rustdesk-org/rdev` fork —— 修了上游
//     crates.io 0.5.3 的 macOS 致命 bug（子线程跑 listen 遇到第一个 key event
//     就让进程静默 abort）。见 Cargo.toml 的 rdev 依赖注释。
//   - 维护 `pressed: HashSet<Mod>` 追踪当前按住的修饰键集合；每次变化后
//     对所有已注册的 modifier-only bindings 做精确匹配（修饰键集合完全相等）。
//   - 通过 `active_ids` 记录"已经触发过 pressed 但还没触发 released"的绑定，
//     确保每次状态转移恰好 emit 一次（state-transition debounce，对齐 FreeFlow
//     `ShortcutMatcher.swift:159-176` 的做法）。
//   - 与 tauri-plugin-global-shortcut 的 combo 路径一样直接驱动 `dictation::on_hotkey`，
//     听写会话不需要区分两个来源。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rdev::{Event, EventType, Key};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};

use crate::hotkey::{BindingId, HotkeyBinding, ModSide, Side, binding_to_mod_sides};

/// 录入模式下，HotkeyField 订阅此事件拿到 press/release，代替 WebView DOM keydown
/// （macOS 上 Fn 键不会产生 DOM 事件，所以 DOM 监听器录不到）。
pub const HOTKEY_RECORDING_EVENT: &str = "openspeech://hotkey-recording";

/// 按键预览通道——仅修饰键（Ctrl/Alt/Shift/Meta/Fn）和 Esc 会跨 IPC 边界。
///
/// **隐私收紧**（2026-04 改）：原先无条件 emit 每一次 press/release，意味着用户在
/// 任何 app 里输入的字母 / 数字 / 中文都会经过 Rust → JS 的 IPC 序列化——尽管
/// 我们没有写盘 / 上传，对隐私敏感用户和第三方审计来说这个 surface 不可接受。
///
/// 现在只 emit 我们真的会用的两类键：
///   - 修饰键 + Fn：HotkeyPreview 给 DOM 拿不到的 Fn 键做视觉反馈
///   - Esc：recording.ts 的双击确认取消 + overlay toast 关闭
/// 字母 / 数字 / 标点 / 方向键 / 功能键等**不再越过进程边界**，rdev 回调里直接
/// 丢弃。HotkeyField 录入模式仍走独立的 HOTKEY_RECORDING_EVENT（用户主动开启
/// 时才全量），不受此过滤影响。
pub const KEY_PREVIEW_EVENT: &str = "openspeech://key-preview";

/// 决定一个 rdev key 是否可以越过 IPC。修饰键 + Fn + Esc 之外一律丢弃。
fn should_emit_preview(key: Key) -> bool {
    use Key::*;
    matches!(
        key,
        ControlLeft
            | ControlRight
            | ShiftLeft
            | ShiftRight
            | Alt
            | AltGr
            | MetaLeft
            | MetaRight
            | Function
            | Escape
    )
}

/// 全局标志：前端进入录入态时 set true，退出时 set false。listen 线程每次
/// callback 读一次（Relaxed 足够，无多线程一致性要求）。开启时 callback 只
/// pass-through 给录入 UI，不参与 binding 匹配——避免录入期间误触发录音。
static RECORDING_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_recording(enabled: bool) {
    RECORDING_ACTIVE.store(enabled, Ordering::SeqCst);
    log::warn!("[modifier_only] recording mode → {enabled}");
}

#[derive(Debug, Clone, Serialize)]
struct RecordingEvent {
    code: String,
    phase: &'static str, // "pressed" | "released"
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyPreviewEvent {
    code: String,
    phase: &'static str,
    // macOS Esc 等非修饰键有 auto-repeat（~30ms 间隔），第二次 KeyPress 没有 release
    // 介于其间。前端 ESC 双击窗口仅 500/1500ms，长按必触发误判。is_repeat=true 让前端
    // 状态机直接丢弃 repeat 事件。修饰键无 auto-repeat，is_repeat 始终 false。
    is_repeat: bool,
}

/// rdev `Key` → 精确的 (修饰键, 左右)。fn 没有左右概念，直接 ModSide::Fn。
/// rdev 0.5 的 `Alt` 是左 Alt、`AltGr` 是右 Alt（命名沿用历史 X11 习惯）。
fn rdev_key_to_mod_side(k: Key) -> Option<ModSide> {
    match k {
        Key::ControlLeft => Some(ModSide::Ctrl(Side::Left)),
        Key::ControlRight => Some(ModSide::Ctrl(Side::Right)),
        Key::Alt => Some(ModSide::Alt(Side::Left)),
        Key::AltGr => Some(ModSide::Alt(Side::Right)),
        Key::ShiftLeft => Some(ModSide::Shift(Side::Left)),
        Key::ShiftRight => Some(ModSide::Shift(Side::Right)),
        Key::MetaLeft => Some(ModSide::Meta(Side::Left)),
        Key::MetaRight => Some(ModSide::Meta(Side::Right)),
        Key::Function => Some(ModSide::Fn),
        _ => None,
    }
}

/// 用 OS 同步 API 查当前**真实**按下的修饰键集合，用来在每个 rdev 事件入口
/// 校准内部 `pressed` 状态——根治 rdev 漏报 release 导致 modifier 永久卡住
/// （日志特征：连续多事件 `pressed_before={Meta}` 不消失，下一次 Ctrl press
/// 立即被算成 Ctrl+Meta 触发 PTT）。
///
/// Windows：`GetAsyncKeyState` 返回最近一次查询以来的物理按键状态，无关 hook
/// 是否漏报；高位 1 = 当前按下。
/// 用细粒度 VK_LCONTROL/VK_RCONTROL/VK_LSHIFT/VK_RSHIFT/VK_LMENU/VK_RMENU/VK_LWIN/VK_RWIN
/// 区分左右，与 binding 的 modSides 严格匹配。
///
/// Fn 键 Windows 没标准 VK，跳过：返回的集合不含 Fn，调用方需保留原 pressed
/// 里 Fn 的状态（`Fn` 仅 macOS 实际可用，Windows 上从不进入 pressed）。
///
/// 非 Windows 平台返回 None。macOS 不整体覆盖，改走 `take_stale_modifiers`
/// 只剔除卡住的键；Linux 仅靠空闲 reset 兜底。
#[cfg(target_os = "windows")]
fn query_real_modifier_state() -> Option<HashSet<ModSide>> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU,
        VK_RSHIFT, VK_RWIN,
    };
    fn down(vk: i32) -> bool {
        // i16 的高位（0x8000）= 当前按下；低位（0x0001）= 自上次查询以来按过，
        // 我们只关心当前是否按住，所以只看高位。
        (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
    }
    let mut s: HashSet<ModSide> = HashSet::new();
    if down(VK_LCONTROL as i32) {
        s.insert(ModSide::Ctrl(Side::Left));
    }
    if down(VK_RCONTROL as i32) {
        s.insert(ModSide::Ctrl(Side::Right));
    }
    if down(VK_LSHIFT as i32) {
        s.insert(ModSide::Shift(Side::Left));
    }
    if down(VK_RSHIFT as i32) {
        s.insert(ModSide::Shift(Side::Right));
    }
    if down(VK_LMENU as i32) {
        s.insert(ModSide::Alt(Side::Left));
    }
    if down(VK_RMENU as i32) {
        s.insert(ModSide::Alt(Side::Right));
    }
    if down(VK_LWIN as i32) {
        s.insert(ModSide::Meta(Side::Left));
    }
    if down(VK_RWIN as i32) {
        s.insert(ModSide::Meta(Side::Right));
    }
    Some(s)
}

#[cfg(not(target_os = "windows"))]
fn query_real_modifier_state() -> Option<HashSet<ModSide>> {
    None
}

/// 查询 macOS 上某个修饰键此刻是否真的按着。硬件态与会话态任一为真就算按下：
/// 远程桌面 / 改键工具注入的按键可能只出现在会话态里。
#[cfg(target_os = "macos")]
fn is_modifier_down(m: ModSide) -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    }
    const COMBINED_SESSION_STATE: i32 = 0;
    const HID_SYSTEM_STATE: i32 = 1;

    // Carbon HIToolbox/Events.h 的 kVK_* 虚拟键码。
    let key: u16 = match m {
        ModSide::Meta(Side::Right) => 54,
        ModSide::Meta(Side::Left) => 55,
        ModSide::Shift(Side::Left) => 56,
        ModSide::Alt(Side::Left) => 58,
        ModSide::Ctrl(Side::Left) => 59,
        ModSide::Shift(Side::Right) => 60,
        ModSide::Alt(Side::Right) => 61,
        ModSide::Ctrl(Side::Right) => 62,
        ModSide::Fn => 63,
    };
    unsafe {
        CGEventSourceKeyState(HID_SYSTEM_STATE, key)
            || CGEventSourceKeyState(COMBINED_SESSION_STATE, key)
    }
}

/// 没有逐键真实状态可查的平台一律视为仍按着，不做剔除。
#[cfg(not(target_os = "macos"))]
fn is_modifier_down(_m: ModSide) -> bool {
    true
}

/// 按下超过这个时长才允许按系统状态剔除。回调可能因主线程繁忙而滞后，此时系统
/// 状态已走到事件前面，刚入账的键若立即核对，快速按放的组合键会被误删。
const STALE_CHECK_AGE: Duration = Duration::from_millis(500);

/// 剔除记录为按下、实际早已松开的修饰键，返回被剔除的键。
///
/// 自动化工具（如 Codex 的电脑操作）会连发一串「松开全部修饰键」。这些键本来就没
/// 按着，flags 不变，而 rdev 只在 flags 变小时才判为松开，于是全部被记成按下。
/// 匹配要求集合完全相等，任何一个残留都会让所有纯修饰键快捷键失灵。
fn take_stale_modifiers(
    pressed: &mut HashSet<ModSide>,
    pressed_at: &mut HashMap<ModSide, Instant>,
    now: Instant,
    is_down: impl Fn(ModSide) -> bool,
) -> Vec<ModSide> {
    let stale: Vec<ModSide> = pressed
        .iter()
        .copied()
        .filter(|m| {
            pressed_at
                .get(m)
                .is_none_or(|t| now.duration_since(*t) >= STALE_CHECK_AGE)
                && !is_down(*m)
        })
        .collect();
    for m in &stale {
        pressed.remove(m);
        pressed_at.remove(m);
    }
    stale
}

/// 把 rdev `Key` 归一化成 UI Events KeyboardEvent.code 兼容的字符串，让前端
/// 录入组件不用再区分"事件源是 DOM 还是 Rust"。Fn 用约定 token `"Fn"`（DOM 里
/// 不存在这个 code，我们自定义）。未知键 fallback 到 Debug 表示，录入 UI 会拒绝。
fn rdev_key_to_code(k: Key) -> String {
    use Key::*;
    match k {
        // Modifiers — 注意 rdev 0.5 的"左 Alt"叫 `Alt`，右 Alt 叫 `AltGr`
        ControlLeft => "ControlLeft",
        ControlRight => "ControlRight",
        ShiftLeft => "ShiftLeft",
        ShiftRight => "ShiftRight",
        Alt => "AltLeft",
        AltGr => "AltRight",
        MetaLeft => "MetaLeft",
        MetaRight => "MetaRight",
        Function => "Fn",
        // Specials
        Space => "Space",
        Return => "Enter",
        Escape => "Escape",
        Tab => "Tab",
        Backspace => "Backspace",
        Delete => "Delete",
        CapsLock => "CapsLock",
        UpArrow => "ArrowUp",
        DownArrow => "ArrowDown",
        LeftArrow => "ArrowLeft",
        RightArrow => "ArrowRight",
        Home => "Home",
        End => "End",
        PageUp => "PageUp",
        PageDown => "PageDown",
        Insert => "Insert",
        // Letters
        KeyA => "KeyA",
        KeyB => "KeyB",
        KeyC => "KeyC",
        KeyD => "KeyD",
        KeyE => "KeyE",
        KeyF => "KeyF",
        KeyG => "KeyG",
        KeyH => "KeyH",
        KeyI => "KeyI",
        KeyJ => "KeyJ",
        KeyK => "KeyK",
        KeyL => "KeyL",
        KeyM => "KeyM",
        KeyN => "KeyN",
        KeyO => "KeyO",
        KeyP => "KeyP",
        KeyQ => "KeyQ",
        KeyR => "KeyR",
        KeyS => "KeyS",
        KeyT => "KeyT",
        KeyU => "KeyU",
        KeyV => "KeyV",
        KeyW => "KeyW",
        KeyX => "KeyX",
        KeyY => "KeyY",
        KeyZ => "KeyZ",
        // Digits (top row)
        Num0 => "Digit0",
        Num1 => "Digit1",
        Num2 => "Digit2",
        Num3 => "Digit3",
        Num4 => "Digit4",
        Num5 => "Digit5",
        Num6 => "Digit6",
        Num7 => "Digit7",
        Num8 => "Digit8",
        Num9 => "Digit9",
        // Function keys
        F1 => "F1",
        F2 => "F2",
        F3 => "F3",
        F4 => "F4",
        F5 => "F5",
        F6 => "F6",
        F7 => "F7",
        F8 => "F8",
        F9 => "F9",
        F10 => "F10",
        F11 => "F11",
        F12 => "F12",
        F13 => "F13",
        F14 => "F14",
        F15 => "F15",
        F16 => "F16",
        F17 => "F17",
        F18 => "F18",
        F19 => "F19",
        F20 => "F20",
        F21 => "F21",
        F22 => "F22",
        F23 => "F23",
        F24 => "F24",
        // Punctuation（覆盖常见的，录入 UI 主要期望字母/F 键/修饰键）
        Minus => "Minus",
        Equal => "Equal",
        LeftBracket => "BracketLeft",
        RightBracket => "BracketRight",
        BackSlash => "Backslash",
        SemiColon => "Semicolon",
        Quote => "Quote",
        Comma => "Comma",
        Dot => "Period",
        Slash => "Slash",
        BackQuote => "Backquote",
        _ => return format!("{:?}", k),
    }
    .to_string()
}

#[derive(Debug, Clone)]
struct ModBinding {
    id: BindingId,
    id_str: String,
    mods: HashSet<ModSide>,
}

pub struct ModifierOnlyState {
    bindings: Vec<ModBinding>,
    pressed: HashSet<ModSide>,
    /// 每个修饰键最近一次按下的入账时刻，供 `take_stale_modifiers` 判断。
    pressed_at: HashMap<ModSide, Instant>,
    active_ids: HashSet<BindingId>,
}

impl Default for ModifierOnlyState {
    fn default() -> Self {
        Self {
            bindings: Vec::new(),
            pressed: HashSet::new(),
            pressed_at: HashMap::new(),
            active_ids: HashSet::new(),
        }
    }
}

pub type SharedModifierOnlyState = Arc<Mutex<ModifierOnlyState>>;

fn parse_binding_id(s: &str) -> Option<BindingId> {
    match s {
        "dictate_ptt" => Some(BindingId::DictatePtt),
        "dictate_toggle" => Some(BindingId::DictateToggle),
        "ask_ai" => Some(BindingId::AskAi),
        "translate" => Some(BindingId::Translate),
        "show_main_window" => Some(BindingId::ShowMainWindow),
        "open_toolbox" => Some(BindingId::OpenToolbox),
        _ => None,
    }
}

/// 进程生命周期内 `rdev::listen` 是否已启动的幂等标志——`rdev::listen` 只能
/// 被调一次，多次调用会 panic 或无效。前端 booted 后通过 invoke 触发启动，
/// 后续重复触发（HMR / 用户操作）必须 short-circuit。
static LISTEN_STARTED: AtomicBool = AtomicBool::new(false);

/// Esc 当前是否处于物理 pressed 状态。macOS 长按 Esc 会触发连续 KeyPress（无 release
/// 介于其间），靠这个标志计算 is_repeat 让前端能丢弃 auto-repeat 帧。
static ESC_PRESSED: AtomicBool = AtomicBool::new(false);

/// Esc 当前是否物理按下（rdev 观测值）。ESC 吞键延后解除时用来等用户松手。
pub fn esc_is_pressed() -> bool {
    ESC_PRESSED.load(Ordering::SeqCst)
}

/// 创建空的 `SharedModifierOnlyState`，**不启动** rdev::listen 线程。在 setup
/// 阶段调用，把空 state 注册到 Tauri Manager 让后续 `apply_bindings` 能安全
/// no-op。真正的 listen 启动由 `start_listener` 做。
///
/// **为什么拆开**：`rdev::listen` 内部首次访问全局键盘流时，macOS 会立即
/// 弹「Keystroke Receiving」授权对话框（IM 未授权时）或在已授权下重新校验。
/// setup 阶段立即弹会被随后 show 的主窗口遮挡。改为前端 booted（主窗口完全
/// 显示、loading 结束）后通过 `hotkey_init_listener` invoke 触发——此时弹框
/// 会正常叠在主窗口之上。
pub fn create_state() -> SharedModifierOnlyState {
    Arc::new(Mutex::new(ModifierOnlyState::default()))
}

/// 启动 rdev::listen 线程。幂等：通过 `LISTEN_STARTED` AtomicBool 保证整个进程
/// 生命周期内最多只启一次。
///
/// **macOS 注册策略（关键）**：rdev 内部用 `CGEventTapCreate(kCGSessionEventTap, ...)`，
/// 此 API 是把 App 写入「输入监控」系统设置列表的**最可靠路径**——首次访问时
/// macOS 会自动弹「Keystroke Receiving」授权对话框 + 把 App 注册到列表。
/// 反观 `IOHIDRequestAccess` 在某些条件下（dev 模式裸二进制 / 签名状态）会静默
/// 失败既不弹框也不注册（这是用户报"输入监控列表里没有 OpenSpeech"的根源）。
///
/// 因此**无条件启动 listen**：未授权时 listen 会失败，但失败的副作用——把 App
/// 注册到列表 + 弹弹框——正是我们要的。用户允许后下次启动 listen 即可工作；
/// 拒绝后用户至少能在系统设置里看到 OpenSpeech 并手动勾选。
///
/// 失败（如 listen 返回 Err）时只打日志不 panic，后续 apply 调用也不会崩，
/// 只是 modifier-only 绑定本会话不工作。
///
/// **遮挡问题**：之前担心 setup 阶段启动 listen 时弹框被主窗口遮挡——已通过
/// 把启动时机推迟到 `hotkey_init_listener` invoke（前端 booted=true 后，主窗口
/// 完全可见）解决。
pub fn start_listener<R: Runtime>(app: AppHandle<R>, state: SharedModifierOnlyState) {
    if LISTEN_STARTED.swap(true, Ordering::SeqCst) {
        log::warn!("[modifier_only] start_listener: already started, skip");
        return;
    }

    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();

    // App 长时间空闲后 macOS 会让 CGEventTap 进入低功耗模式，恢复时常会丢一个事件
    // （典型是漏 release）——`s.active_ids` 残留导致下一次按下被判为"未变化"，
    // 用户感知"必须按两下才能激活"。+ cmd-tab 切窗口期间偶发漏发 modifier release
    // 也会卡死同一 binding。统一用空闲时长门槛 reset：本次事件距上次 > 阈值就先
    // 清掉 pressed / active_ids，让下一帧从干净状态重新匹配。
    let last_event_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    const IDLE_RESET: std::time::Duration = std::time::Duration::from_secs(30);

    std::thread::spawn(move || {
        log::warn!("[modifier_only] starting rdev::listen thread");
        let result = rdev::listen(move |event: Event| {
            let (key, is_press) = match event.event_type {
                EventType::KeyPress(k) => (k, true),
                EventType::KeyRelease(k) => (k, false),
                _ => return,
            };

            // 诊断 trace：每个进入 rdev callback 的修饰键事件都打一行，方便用户复现
            // "按某个键导致主窗激活"时，回看日志判断到底是 binding 命中、ghost 路径，
            // 还是根本没进 hotkey 子系统。仅修饰键 + Fn 进 trace（与 should_emit_preview
            // 同集合），其它键不打——按 KeyPreview 注释的隐私 / 噪声原则。
            if rdev_key_to_mod_side(key).is_some() {
                let pressed_snapshot = state_clone
                    .lock()
                    .ok()
                    .map(|s| format!("{:?}", s.pressed))
                    .unwrap_or_else(|| "<lock-poisoned>".to_string());
                log::debug!(
                    "[modifier_only] event key={key:?} phase={} pressed_before={pressed_snapshot}",
                    if is_press { "press" } else { "release" },
                );
            }

            // 空闲超阈值则视为状态可能与系统不同步，先 reset 再处理本次事件。
            let stale = {
                let mut last = match last_event_at.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                let now = Instant::now();
                let stale = last.map_or(false, |t| now.duration_since(t) > IDLE_RESET);
                *last = Some(now);
                stale
            };
            if stale {
                if let Ok(mut s) = state_clone.lock() {
                    if !s.pressed.is_empty() || !s.active_ids.is_empty() {
                        log::warn!(
                            "[modifier_only] idle > {}s → reset stale state (pressed={}, active={})",
                            IDLE_RESET.as_secs(),
                            s.pressed.len(),
                            s.active_ids.len()
                        );
                        s.pressed.clear();
                        s.pressed_at.clear();
                        s.active_ids.clear();
                    }
                }
            }

            // 录入模式：额外 pass-through 给录入 UI（HotkeyField 用的），同时
            // short-circuit binding 匹配——否则录入时按下 Fn 会顺带触发原 dictate_ptt。
            // 录入是用户主动开启的有限窗口，需要全量按键以让用户能为任意键设绑定，
            // 所以这条通道不做过滤；KEY_PREVIEW 走过滤后的版本。
            let recording = RECORDING_ACTIVE.load(Ordering::Relaxed);
            if recording {
                let evt = RecordingEvent {
                    code: rdev_key_to_code(key),
                    phase: if is_press { "pressed" } else { "released" },
                };
                if let Err(e) = app_clone.emit(HOTKEY_RECORDING_EVENT, evt) {
                    log::warn!("[modifier_only] emit recording failed: {e:?}");
                }
                return;
            }

            // 预览通道：仅修饰键 / Fn / Esc 跨 IPC，其余按键**不离开 Rust**。
            // 见 KEY_PREVIEW_EVENT 注释（隐私收紧）。
            if should_emit_preview(key) {
                let is_repeat = if key == Key::Escape {
                    if is_press {
                        ESC_PRESSED.swap(true, Ordering::SeqCst)
                    } else {
                        ESC_PRESSED.store(false, Ordering::SeqCst);
                        false
                    }
                } else {
                    false
                };
                // ESC 取消听写：Rust 直接处理，不经 webview（主窗后台被节流也能立即生效）。
                if key == Key::Escape && is_press && !is_repeat {
                    crate::dictation::on_esc();
                }
                let preview = KeyPreviewEvent {
                    code: rdev_key_to_code(key),
                    phase: if is_press { "pressed" } else { "released" },
                    is_repeat,
                };
                let _ = app_clone.emit(KEY_PREVIEW_EVENT, preview);
            }

            let Some(m) = rdev_key_to_mod_side(key) else {
                return;
            };

            let (newly_pressed_ids, newly_released_ids): (
                Vec<(BindingId, String)>,
                Vec<(BindingId, String)>,
            ) = {
                let mut s = match state_clone.lock() {
                    Ok(s) => s,
                    Err(_) => return, // poisoned
                };

                let mut newly_pressed: Vec<(BindingId, String)> = Vec::new();
                let mut newly_released: Vec<(BindingId, String)> = Vec::new();

                // 优先用 OS 同步 API 校准 pressed（目前 Windows 实现，macOS/Linux 后续）。
                // 兜的是 Windows LL hook 在双修饰键同时释放（典型 Win+Ctrl）时 OS
                // 会"mask"掉其中一个 KEYUP 的副作用——这是 OS 抑制开始菜单弹出的副
                // 产物，AutoHotkey 圈记录已久。rdev 忠实转发它收到的事件，hook 队列
                // 里就缺那条 release，所以"幽灵 modifier 卡住"的根因是 OS 不是 rdev。
                // 典型症状：日志里连续多个事件 `pressed_before={Meta}` 不消失，下一
                // 次 Ctrl press 立刻被算成 Ctrl+Meta 命中 PTT 错误响声。校准后 pressed
                // = OS 真实物理状态 + 本次事件（hook 内 OS 状态尚未含本次事件），无需 ghost 检测。
                let os_synced = if let Some(real) = query_real_modifier_state() {
                    // Fn 仅 macOS 走 rdev::Key::Function 路径，Windows 永远不会进入
                    // pressed；此处保留 had_fn 是面向"将来 macOS 也接入校准"的预留。
                    let had_fn = s.pressed.contains(&ModSide::Fn);
                    let prev = s.pressed.clone();
                    s.pressed = real;
                    if had_fn {
                        s.pressed.insert(ModSide::Fn);
                    }
                    // LL hook 回调发生在 OS 异步键状态更新之前（MSDN LowLevelKeyboardProc
                    // 明确说明），GetAsyncKeyState 读到的不含本次事件。必须手动叠加，
                    // 否则第二个修饰键按下那帧匹配不上，要等修饰键 auto-repeat（~250-500ms）
                    // 的下一帧才触发，快按直接不触发——即 Windows 上"快捷键不好按"。
                    if is_press {
                        s.pressed.insert(m);
                    } else {
                        s.pressed.remove(&m);
                    }
                    if prev != s.pressed {
                        // 两类 correction 都是预期、可重现、自动兜底的，全走 debug：
                        //   - "filled in"：chord 中第二个键尚未到达 rdev 时，OS 先于
                        //     rdev 知道全集，correction 把另一个键补进来。
                        //   - "removed stale"：双修饰键释放时 OS 吞掉一个 KEYUP，
                        //     下一个事件入口处 OS 同步把卡住的 modifier 清掉。
                        // 两路都不代表 bug，留 debug 仅供排查"PTT 错触发/不触发"时按时
                        // 序追状态。如果未来真出新问题（PTT 没响、误响），症状会在更
                        // 高层暴露，那时再回看这里的 debug 流水。
                        let removed: HashSet<ModSide> =
                            prev.difference(&s.pressed).cloned().collect();
                        if !removed.is_empty() {
                            log::debug!(
                                "[modifier_only] OS sync removed stale modifier(s): {:?} (prev={:?} → {:?}, event {:?} {})",
                                removed,
                                prev,
                                s.pressed,
                                key,
                                if is_press { "press" } else { "release" },
                            );
                        } else {
                            log::debug!(
                                "[modifier_only] OS sync filled in: {:?} → {:?} (event {:?} {})",
                                prev,
                                s.pressed,
                                key,
                                if is_press { "press" } else { "release" },
                            );
                        }
                    }
                    true
                } else {
                    false
                };

                if !os_synced {
                    let now = Instant::now();
                    let state = &mut *s;
                    let stale = take_stale_modifiers(
                        &mut state.pressed,
                        &mut state.pressed_at,
                        now,
                        is_modifier_down,
                    );
                    if !stale.is_empty() {
                        log::warn!("[modifier_only] dropped stuck modifier(s): {stale:?}");
                    }

                    // rdev 在 enigo 合成事件 / cmd-tab / 空间切换 / CGEventTap 短暂掉线
                    // 期间会丢事件，且 macOS 会在 🌐/Fn 被系统消费（如切输入法）时吞掉
                    // press 只送 release。两类不一致信号只记日志、不做恢复：
                    //
                    //   1) ghost release（release 但 pressed 不含此键）—— 漏了 press。
                    //      不补合成 press：PTT 在 release 时刻才补 press 等于启动后立即
                    //      自取消，只会产生"提示音 + overlay 闪现"的幽灵脉冲。
                    //   2) ghost press（press 但 pressed 已含此键）—— 漏了 release。
                    //
                    // 仅在没有 OS 校准时走此分支（macOS/Linux 当前路径）。
                    let ghost_release = !is_press && !s.pressed.contains(&m);
                    let ghost_press = is_press && s.pressed.contains(&m);
                    let is_ghost = ghost_release || ghost_press;

                    if is_ghost {
                        log::warn!(
                            "[modifier_only] ghost {phase} on {key:?} \
                             (pressed={:?}, active={:?}) — preserving state",
                            s.pressed,
                            s.active_ids,
                            phase = if ghost_press { "press" } else { "release" },
                        );
                    }

                    if is_press {
                        s.pressed.insert(m);
                        s.pressed_at.insert(m, now);
                    } else {
                        s.pressed.remove(&m);
                        s.pressed_at.remove(&m);
                    }
                }

                // exact match 保留"修饰键集合完全相等"的语义。
                let matching: HashSet<BindingId> = s
                    .bindings
                    .iter()
                    .filter(|b| b.mods == s.pressed)
                    .map(|b| b.id)
                    .collect();

                for b in &s.bindings {
                    let was_active = s.active_ids.contains(&b.id);
                    let is_active = matching.contains(&b.id);
                    if !was_active && is_active {
                        newly_pressed.push((b.id, b.id_str.clone()));
                    } else if was_active && !is_active {
                        newly_released.push((b.id, b.id_str.clone()));
                    }
                }

                s.active_ids = matching;
                (newly_pressed, newly_released)
            };

            for (id, id_str) in newly_pressed_ids {
                log::warn!("[modifier_only] pressed: {id_str} id={id:?}");
                if super::maybe_block_for_meeting(&app_clone, id, "pressed") {
                    continue;
                }
                if super::is_recording_binding(id) {
                    crate::dictation::on_hotkey(id, true, super::event_at_unix_ms());
                }
            }
            for (id, id_str) in newly_released_ids {
                log::warn!("[modifier_only] released: {id_str} id={id:?}");
                // 会议拦截的按下已记在 set 里，这里一并吞掉对应的松开。
                let _ = super::maybe_block_for_meeting(&app_clone, id, "released");
            }
        });
        if let Err(e) = result {
            log::warn!(
                "[modifier_only] rdev::listen exited with error: {e:?}. \
                 modifier-only / Fn bindings will not work this session. \
                 Check macOS Accessibility / Input Monitoring permissions."
            );
        }
    });
}

/// 暴露当前真实按住的 (mod, side) 集合给 combo handler 做二次校验。
/// 实现：优先调 OS 同步 API（Windows）；macOS/Linux 当前 fallback 到内部 pressed
/// 缓存——足够 combo handler 用，因为 combo handler 是被 OS 在用户刚按下主键的瞬间
/// 触发的，pressed 缓存几乎不会过时（rdev 与 OS 触发先后差异 < 1ms）。
pub fn current_pressed(state: &SharedModifierOnlyState) -> HashSet<ModSide> {
    if let Some(real) = query_real_modifier_state() {
        return real;
    }
    state.lock().map(|s| s.pressed.clone()).unwrap_or_default()
}

/// 从 apply_bindings 调用：用当前快照替换已注册的 modifier-only bindings。
/// 同时清掉 `active_ids`（但不清 `pressed`），避免切换绑定时漏发 released。
pub fn apply(
    state: &SharedModifierOnlyState,
    bindings: &[(String, HotkeyBinding)],
) -> Result<(), String> {
    let mut new_bindings: Vec<ModBinding> = Vec::new();
    for (id_str, b) in bindings {
        if b.kind != "modifierOnly" {
            continue;
        }
        if !b.code.is_empty() {
            log::warn!(
                "[modifier_only]   skip {id_str}: kind=modifierOnly but code={:?} (must be empty)",
                b.code
            );
            continue;
        }
        let Some(id) = parse_binding_id(id_str) else {
            log::warn!("[modifier_only]   skip unknown id: {id_str}");
            continue;
        };
        let mods: HashSet<ModSide> = binding_to_mod_sides(b);
        if mods.is_empty() {
            log::warn!("[modifier_only]   skip {id_str}: empty mods after parse");
            continue;
        }
        new_bindings.push(ModBinding {
            id,
            id_str: id_str.clone(),
            mods,
        });
    }

    let mut s = state.lock().map_err(|e| e.to_string())?;
    log::warn!(
        "[modifier_only] apply: {} binding(s) registered",
        new_bindings.len()
    );
    for b in &new_bindings {
        log::warn!("[modifier_only]   - {} mods={:?}", b.id_str, b.mods);
    }
    s.bindings = new_bindings;
    s.active_ids.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FN: ModSide = ModSide::Fn;
    const LEFT_CTRL: ModSide = ModSide::Ctrl(Side::Left);
    const RIGHT_CTRL: ModSide = ModSide::Ctrl(Side::Right);

    fn run(
        keys: &[ModSide],
        age: Duration,
        down: &[ModSide],
    ) -> (HashSet<ModSide>, HashSet<ModSide>) {
        let start = Instant::now();
        let mut pressed: HashSet<ModSide> = keys.iter().copied().collect();
        let mut pressed_at = keys.iter().map(|m| (*m, start)).collect();
        let stale = take_stale_modifiers(&mut pressed, &mut pressed_at, start + age, |m| {
            down.contains(&m)
        });
        (pressed, stale.into_iter().collect())
    }

    /// 自动化工具留下的残留要清掉，用户真按着的 Fn 必须留下。
    #[test]
    fn drops_stuck_modifiers_and_keeps_held_ones() {
        let (pressed, stale) = run(&[FN, RIGHT_CTRL], STALE_CHECK_AGE, &[FN]);
        assert_eq!(pressed, HashSet::from([FN]));
        assert_eq!(stale, HashSet::from([RIGHT_CTRL]));
    }

    /// 回调滞后时系统状态可能已是松开，刚按下的组合键不能被误删。
    #[test]
    fn keeps_recent_presses_even_if_already_released() {
        let (pressed, stale) = run(&[FN, LEFT_CTRL], Duration::from_millis(100), &[]);
        assert_eq!(pressed, HashSet::from([FN, LEFT_CTRL]));
        assert!(stale.is_empty());
    }
}
