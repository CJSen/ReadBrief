//! macOS 划词捕获。
//!
//! 两条路,先快后慢:
//!   1. Accessibility(毫秒级,无副作用)——多路尝试,尽量不落到第 2 步
//!   2. 进程内模拟 ⌘C + 轮询剪贴板(等 changeCount 变 ≤400ms,变化后等文本可读
//!      ≤200ms;200ms 内毫无变化则补发一次 ⌘C)
//!
//! 原则:**每一次落地都立刻还原**,让「选词停留在剪贴板」的窗口保持毫秒级;
//! 返回后由 1.5s 后台看守兜住「迟到落地」,保证最后写入剪贴板的永远是还原动作。
//! 只有这样,剪贴板管理器(如 PasteNow)才不会把选词留成一条历史记录。
//!
//! `Outcome` 带回诊断字段(AX 耗时、⌘C 是否发出/补发、changeCount 变化量、前台应用),
//! 由 shortcuts.rs 落日志 —— 区分「AX 卡住」「⌘C 没发出」「⌘C 发出但剪贴板没变」。
//!
//! 为什么不再用 `selection` crate:它的 macOS 实现只有「读 AXSelectedText → 起
//! `osascript` 子进程跑 40 行 AppleScript」。后者每次都要付子进程启动、Foundation/AppKit
//! 框架加载、两次音量查询、写死的 `delay 0.1`、整份剪贴板读写 —— 实测 0.4~1.5s,
//! 且剪贴板含非文本数据时会抛 -1700 直接失败。这里改为进程内 CGEvent + 轮询,
//! 典型 60~200ms。
//!
//! AX 多路尝试的意义:很多应用(终端、Electron、自绘 UI)不实现 `AXSelectedText`,
//! 但焦点元素本身是可达的,部分还能通过 `AXSelectedTextRange` + 参数化属性
//! `AXStringForRange` 拿到选区。命中即完全不用碰剪贴板。

use std::time::{Duration, Instant};

use accessibility_ng::{AXAttribute, AXUIElement};
use accessibility_sys_ng::{
    kAXFocusedUIElementAttribute, kAXFocusedWindowAttribute, kAXParentAttribute,
    kAXSelectedTextAttribute, kAXSelectedTextRangeAttribute,
    kAXStringForRangeParameterizedAttribute,
};
// 注意:必须用 core-foundation 0.9(cf09)—— accessibility-ng 的 AXAttribute 签名绑定的
// 是 0.9 的 CFString,与本 crate 其它地方用的 0.10 是不同类型,混用会编译失败。
use cf09::base::CFType;
use cf09::string::CFString;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSData, NSString};

/// AX 单次跨进程调用的超时。系统默认是秒级:目标应用主线程卡住时,
/// 快捷键会表现为「按了完全没反应」,这里压到 250ms 立刻降级。
const AX_TIMEOUT_SECS: f32 = 0.25;
/// 等目标应用把选区写进剪贴板(changeCount 变化)的预算。
/// 首次注入的 ⌘C 在冷路径上可能被丢弃/迟到,260ms 实测会在「首次按快捷键」时
/// 打满超时 → 判空(见 readbrief.log 中 281~287ms = AX ~25 + 本超时 260)。
const CHANGE_TIMEOUT: Duration = Duration::from_millis(400);
/// changeCount 已变后,等文本 flavor 真正可读的追加预算(非文本复制/惰性写入)。
const TEXT_TIMEOUT: Duration = Duration::from_millis(200);
/// 剪贴板轮询间隔
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// 首次注入后剪贴板仍未变化时,补发一次 ⌘C 的时刻(解决首次注入被目标应用丢弃)
const RESEND_AFTER: Duration = Duration::from_millis(200);
/// 补发的 ⌘C 自己的等待预算(实测慢复制落地最迟约 350ms)
const RESEND_GRACE: Duration = Duration::from_millis(300);
/// 返回后看守「迟到复制」的时间窗:首个复制若在返回后才落地,会把剪贴板永久留在选词上
const LATE_GUARD: Duration = Duration::from_millis(1500);
/// 后台看守的轮询间隔(比前台粗,降低无谓唤醒)
const GUARD_POLL: Duration = Duration::from_millis(20);
/// AX 子树扫描的限深/限点/时间预算(只为了找 AXWebArea,不能拖慢取词)
const AX_SCAN_DEPTH: usize = 4;
const AX_SCAN_MAX_NODES: usize = 48;
const AX_SCAN_BUDGET: Duration = Duration::from_millis(80);
/// 剪贴板快照上限:超过则放弃保真还原,只保文本(避免为一张大图吃掉几十 MB 内存)
const SNAPSHOT_CAP: usize = 8 * 1024 * 1024;
/// macOS 虚拟键码 kVK_ANSI_C
const KEY_C: u16 = 8;

/// ⌘C 兜底路径的诊断信息(只含计数/标识,不含任何用户文本)
pub struct CopyDiag {
    /// CGEvent 注入是否成功发出(false = CGEventSource/keyboard_event 创建失败)
    pub posted: bool,
    /// 是否补发过一次 ⌘C
    pub resent: bool,
    /// 观察到目标应用写入剪贴板的次数(每次都会立刻还原)
    pub landings: u8,
    /// 前台还原剪贴板的次数
    pub restored: u8,
    /// 是否启动了后台「迟到落地」看守
    pub guard: bool,
}

pub struct Outcome {
    pub text: String,
    /// 实际命中的路径:ax / clipboard / none
    pub path: &'static str,
    pub elapsed_ms: u128,
    /// AX 阶段耗时(用于区分「AX 卡住」与「⌘C 没生效」)
    pub ax_ms: u128,
    /// 只在走了 ⌘C 兜底路径时存在
    pub copy: Option<CopyDiag>,
    /// 捕获瞬间的前台应用(bundle id + pid):若非目标应用,⌘C 必然打空
    pub front: String,
}

pub fn capture() -> Outcome {
    let started = Instant::now();
    let front = frontmost_app();

    let ax_started = Instant::now();
    let ax = ax_capture();
    let ax_ms = ax_started.elapsed().as_millis();

    if let Some(text) = ax {
        return Outcome {
            text,
            path: "ax",
            elapsed_ms: started.elapsed().as_millis(),
            ax_ms,
            copy: None,
            front,
        };
    }

    let (text, copy) = copy_via_cmd_c();
    let path = if text.is_some() { "clipboard" } else { "none" };
    Outcome {
        text: text.unwrap_or_default(),
        path,
        elapsed_ms: started.elapsed().as_millis(),
        ax_ms,
        copy: Some(copy),
        front,
    }
}

/// 捕获瞬间的前台应用,形如 `com.google.Chrome(1234)`;取不到时为 `-`。
/// 诊断用:⌘C 是注入到前台应用的,前台不是用户正在看的目标应用时必然捕获为空。
fn frontmost_app() -> String {
    use objc2_app_kit::NSWorkspace;

    let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
        return "-".to_string();
    };
    let pid = app.processIdentifier();
    if let Some(bid) = app.bundleIdentifier() {
        return format!("{bid}({pid})");
    }
    if let Some(name) = app.localizedName() {
        return format!("{name}({pid})");
    }
    pid.to_string()
}

// ═══════════════ 1. Accessibility ═══════════════

/// accessibility-ng 的 `AXAttribute::new` 只定义在 `AXAttribute<CFType>` 上,
/// 因此统一按 CFType 读取,再 downcast 到具体类型(与 selection crate 的做法一致)。
fn attr(name: &str) -> AXAttribute<CFType> {
    AXAttribute::new(&CFString::new(name))
}

fn as_string(value: CFType) -> Option<String> {
    let text = value.downcast_into::<CFString>()?.to_string();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn as_element(value: CFType) -> Option<AXUIElement> {
    value.downcast_into::<AXUIElement>()
}

/// 读一个元素的 `AXSelectedText`;空串与失败一律视为「没有」。
fn selected_text_of(el: &AXUIElement) -> Option<String> {
    as_string(el.attribute(&attr(kAXSelectedTextAttribute)).ok()?)
}

/// `AXSelectedText` 不可用时的备选:先取 `AXSelectedTextRange`(返回 AXValue),
/// 再把它原样作为参数喂给参数化属性 `AXStringForRange` 取回文本。
fn text_for_selected_range(el: &AXUIElement) -> Option<String> {
    let range = el.attribute(&attr(kAXSelectedTextRangeAttribute)).ok()?;
    as_string(
        el.parameterized_attribute(&attr(kAXStringForRangeParameterizedAttribute), &range)
            .ok()?,
    )
}

fn ax_capture() -> Option<String> {
    let system = AXUIElement::system_wide();
    let _ = system.set_messaging_timeout(AX_TIMEOUT_SECS);

    let focused = as_element(
        system
            .attribute(&attr(kAXFocusedUIElementAttribute))
            .ok()?,
    )?;
    let _ = focused.set_messaging_timeout(AX_TIMEOUT_SECS);

    // 候选元素:焦点元素 → 父链 3 层 → 焦点窗口。
    // 有些应用把选区挂在容器/窗口上,焦点落在一个没有选中概念的子控件里。
    let mut candidates: Vec<AXUIElement> = vec![focused.clone()];
    let mut cursor = focused;
    for _ in 0..3 {
        let Some(parent) = cursor
            .attribute(&attr(kAXParentAttribute))
            .ok()
            .and_then(as_element)
        else {
            break;
        };
        let _ = parent.set_messaging_timeout(AX_TIMEOUT_SECS);
        candidates.push(parent.clone());
        cursor = parent;
    }
    let focused_window = system
        .attribute(&attr(kAXFocusedWindowAttribute))
        .ok()
        .and_then(as_element);
    if let Some(window) = focused_window.as_ref() {
        let _ = window.set_messaging_timeout(AX_TIMEOUT_SECS);
        candidates.push(window.clone());
    }

    // 第一轮:AXSelectedText(最普遍)
    for el in &candidates {
        if let Some(text) = selected_text_of(el) {
            return Some(text);
        }
    }
    // 第二轮:Range + 参数化属性(部分 NSTextView / WebView 只支持这条)
    for el in &candidates {
        if let Some(text) = text_for_selected_range(el) {
            return Some(text);
        }
    }

    // 第三轮:网页类应用(Chromium / WebKit)的选区通常挂在 AXWebArea 上,
    // 而焦点元素可能落在它的兄弟节点或窗口容器里。从焦点窗口限深找到 WebArea,
    // 再试同一组读取方式 —— 纯读取,不改任何应用状态(不强制开无障碍树)。
    if let Some(window) = focused_window.as_ref() {
        for el in find_web_areas(window) {
            if let Some(text) = selected_text_of(&el) {
                return Some(text);
            }
            if let Some(text) = text_for_selected_range(&el) {
                return Some(text);
            }
        }
    }
    None
}

/// 从 `root` 起广度优先找「选区可能挂在其上」的元素(AXWebArea / 文本控件)。
/// 三重预算(深度/节点数/耗时)是必须的:A 每个节点都要一次跨进程 IPC,
/// 目标应用主线程卡住时没有预算会直接把快捷键拖长。
fn find_web_areas(root: &AXUIElement) -> Vec<AXUIElement> {
    use std::collections::VecDeque;

    let started = Instant::now();
    let mut found: Vec<AXUIElement> = Vec::new();
    let mut queue: VecDeque<(AXUIElement, usize)> = VecDeque::new();
    queue.push_back((root.clone(), 0));
    let mut visited = 0usize;

    while let Some((el, depth)) = queue.pop_front() {
        if depth > AX_SCAN_DEPTH || visited >= AX_SCAN_MAX_NODES {
            break;
        }
        if visited > 0 && started.elapsed() >= AX_SCAN_BUDGET {
            break;
        }
        visited += 1;

        let role = el
            .attribute(&AXAttribute::role())
            .ok()
            .map(|r| r.to_string())
            .unwrap_or_default();

        // 命中目标就不再下探:AXWebArea 下面是整棵 DOM,量级不可控
        if role == "AXWebArea" || role == "AXTextField" || role == "AXTextArea" {
            found.push(el);
            continue;
        }
        if !is_container(&role) {
            continue;
        }
        let Ok(children) = el.attribute(&AXAttribute::children()) else {
            continue;
        };
        for child in children.iter() {
            let child: AXUIElement = (*child).clone();
            let _ = child.set_messaging_timeout(AX_TIMEOUT_SECS);
            queue.push_back((child, depth + 1));
        }
    }
    found
}

/// 只下探容器类角色,避免在无关的控件树上浪费 IPC 预算。
/// 空角色照样下探:部分自绘应用不返回 AXRole 但仍有可用的子树。
fn is_container(role: &str) -> bool {
    role.is_empty()
        || matches!(
            role,
            "AXWindow"
                | "AXGroup"
                | "AXSplitGroup"
                | "AXTabGroup"
                | "AXScrollArea"
                | "AXLayoutArea"
                | "AXLayoutItem"
                | "AXGenericElement"
                | "AXList"
                | "AXOutline"
                | "AXTable"
                | "AXRow"
                | "AXCell"
                | "AXApplication"
        )
}

// ═══════════════ 2. 进程内 ⌘C 兜底 ═══════════════

/// 剪贴板快照:每个 item 保留全部 flavor 的原始字节
type Snapshot = Vec<Vec<(String, Vec<u8>)>>;

fn snapshot(pb: &NSPasteboard) -> Snapshot {
    let mut out: Snapshot = Vec::new();
    let Some(items) = pb.pasteboardItems() else {
        return out;
    };
    let mut total = 0usize;
    for item in items.iter() {
        let mut flavors: Vec<(String, Vec<u8>)> = Vec::new();
        for ty in item.types().iter() {
            let Some(data) = item.dataForType(&ty) else {
                continue;
            };
            let bytes = data.to_vec();
            total += bytes.len();
            // 超限就放弃保真还原(返回空快照 → 还原退化为只保文本)
            if total > SNAPSHOT_CAP {
                return Vec::new();
            }
            flavors.push((ty.to_string(), bytes));
        }
        out.push(flavors);
    }
    out
}

/// 让剪贴板管理器跳过「我们自己的还原写入」的标记类型(nspasteboard.org 社区约定
/// + 1Password / 老牌约定)。实测 PasteNow 认这套:nspasteboard.org 的
/// `TransientType` 写入不会被记成一条历史。
///
/// 为什么必须标记:还原写回的是**用户原来的剪贴板内容**,写入方却是 ReadBrief,
/// 且发生在目标应用在前台时 —— 不标记的话,剪贴板管理器会把旧条目的「来源应用」
/// 改成本次的前台应用(实测:一条本该属于别的应用的条目,图标漂成了发起取词的应用)。
const IGNORE_MARKERS: [&str; 4] = [
    "org.nspasteboard.TransientType",
    "org.nspasteboard.ConcealedType",
    "com.agilebits.onepassword",
    "de.petermaurer.TransientPasteboardType",
];

fn mark_ignored(item: &NSPasteboardItem) {
    let empty: &[u8] = &[];
    for ty in IGNORE_MARKERS {
        let key = NSString::from_str(ty);
        item.setData_forType(&NSData::with_bytes(empty), &key);
    }
}

/// 还原剪贴板。快照为空(超限或原本就空)时退化为「只还原文本」。
/// 取 `&Snapshot` 而非所有权:每次落地都要还原一次,返回后后台看守还可能要再还原。
fn restore(pb: &NSPasteboard, snap: &Snapshot, fallback_text: Option<&str>) {
    pb.clearContents();
    if snap.is_empty() {
        if let Some(text) = fallback_text {
            let item = NSPasteboardItem::new();
            let ns = NSString::from_str(text);
            item.setString_forType(&ns, unsafe { NSPasteboardTypeString });
            mark_ignored(&item);
            let objects = vec![objc2::runtime::ProtocolObject::from_retained(item)];
            let array = NSArray::from_retained_slice(&objects);
            pb.writeObjects(&array);
        }
        return;
    }

    let mut objects = Vec::with_capacity(snap.len());
    for flavors in snap {
        let item = NSPasteboardItem::new();
        for (ty, bytes) in flavors {
            let key = NSString::from_str(ty);
            let data = NSData::with_bytes(bytes);
            item.setData_forType(&data, &key);
        }
        // 每个 item 都打标记:整次写入对剪贴板管理器不可见
        mark_ignored(&item);
        objects.push(objc2::runtime::ProtocolObject::from_retained(item));
    }
    let array = NSArray::from_retained_slice(&objects);
    pb.writeObjects(&array);
}

fn post_cmd_c() -> bool {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(down) = CGEvent::new_keyboard_event(source.clone(), KEY_C, true) else {
        return false;
    };
    let Ok(up) = CGEvent::new_keyboard_event(source, KEY_C, false) else {
        return false;
    };
    // 显式把修饰键设为「仅 Command」:快捷键(如 ⌘⇧Z)的 Shift 可能还被按着,
    // 不覆盖会变成 ⌘⇧C,在终端里是另一个动作。
    down.set_flags(CGEventFlags::CGEventFlagCommand);
    up.set_flags(CGEventFlags::CGEventFlagCommand);
    down.post(CGEventTapLocation::HID);
    std::thread::sleep(Duration::from_millis(2));
    up.post(CGEventTapLocation::HID);
    true
}

/// 读剪贴板文本;空串视为「还没有」。
fn read_text(pb: &NSPasteboard) -> Option<String> {
    pb.stringForType(unsafe { NSPasteboardTypeString })
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
}

/// 在 `budget` 内轮询等文本 flavor 可读(目标应用可能先声明 flavor、稍后才给数据)。
fn wait_text(pb: &NSPasteboard, budget: Duration) -> Option<String> {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(text) = read_text(pb) {
            return Some(text);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn copy_via_cmd_c() -> (Option<String>, CopyDiag) {
    // 取词线程是 std::thread 起的,默认没有 autorelease pool;
    // 剪贴板相关调用会产出 autoreleased 对象,不兜池子会持续泄漏并刷控制台告警
    objc2::rc::autoreleasepool(|_pool| {
        let mut diag = CopyDiag {
            posted: false,
            resent: false,
            landings: 0,
            restored: 0,
            guard: false,
        };
        let pb = NSPasteboard::generalPasteboard();
        let before = pb.changeCount();
        let saved_text = pb
            .stringForType(unsafe { NSPasteboardTypeString })
            .map(|s| s.to_string());
        let snap = snapshot(&pb);

        diag.posted = post_cmd_c();
        if !diag.posted {
            return (None, diag);
        }

        let posted_at = Instant::now();
        let mut deadline = posted_at + CHANGE_TIMEOUT;
        let mut seen = before;
        let mut text: Option<String> = None;

        while Instant::now() < deadline {
            let count = pb.changeCount();
            if count == seen {
                // 首次注入可能被目标应用丢弃/迟到:补发一次(只补一次),并给它自己的预算
                if diag.landings == 0 && !diag.resent && posted_at.elapsed() >= RESEND_AFTER {
                    if !post_cmd_c() {
                        break;
                    }
                    diag.resent = true;
                    deadline = Instant::now() + RESEND_GRACE;
                    seen = pb.changeCount();
                }
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }

            // 目标应用写了剪贴板:先取文本(最多 TEXT_TIMEOUT),随即还原。
            // 「先还原再管补发」是这里的关键:每次落地都还原,选词在剪贴板上
            // 只停留毫秒级,剪贴板管理器来不及记录。
            diag.landings = diag.landings.saturating_add(1);
            seen = count;
            if let Some(t) = wait_text(&pb, TEXT_TIMEOUT) {
                text = Some(t);
            }
            restore(&pb, &snap, saved_text.as_deref());
            diag.restored = diag.restored.saturating_add(1);
            // 还原本身也会改 changeCount;重新对齐基准,避免把自己的写入当成新落地
            seen = pb.changeCount();

            if text.is_some() {
                break;
            }
            // 非文本复制:可能还有第二个 flavor 稍后到达,在追加预算里再等一轮
            deadline = Instant::now() + TEXT_TIMEOUT;
        }

        // 后台看守:首个复制若在返回之后才落地,会再把剪贴板写成选词且无人还原。
        // 只在「落地内容 == 刚捕获的文本」时还原,用户自己复制的新内容一律不碰。
        if let Some(copied) = text.clone() {
            diag.guard = true;
            spawn_late_guard(snap, saved_text, copied, seen);
        }

        (text, diag)
    })
}

/// 返回后看守 1.5s 的「迟到落地」。必须放后台线程:它会睡到窗口结束,
/// 放在取词线程上会直接把浮窗弹出延后一秒多。
fn spawn_late_guard(snap: Snapshot, saved_text: Option<String>, copied: String, baseline: isize) {
    std::thread::spawn(move || {
        objc2::rc::autoreleasepool(|_pool| {
            let pb = NSPasteboard::generalPasteboard();
            let deadline = Instant::now() + LATE_GUARD;
            let mut seen = baseline;
            while Instant::now() < deadline {
                std::thread::sleep(GUARD_POLL);
                let count = pb.changeCount();
                if count == seen {
                    continue;
                }
                seen = count;
                let is_ours = read_text(&pb).is_some_and(|t| t.trim() == copied.trim());
                if !is_ours {
                    // 用户在这 1.5s 里自己复制了别的内容 —— 收手,别再动他的剪贴板
                    return;
                }
                restore(&pb, &snap, saved_text.as_deref());
                seen = pb.changeCount();
            }
        })
    });
}
