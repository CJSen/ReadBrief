//! macOS 划词捕获。
//!
//! 两条路,先快后慢:
//!   1. Accessibility(毫秒级,无副作用)——多路尝试,尽量不落到第 2 步
//!   2. 进程内模拟 ⌘C + 轮询剪贴板(百毫秒级)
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
/// 等目标应用把选区写进剪贴板的上限
const COPY_TIMEOUT: Duration = Duration::from_millis(260);
/// 剪贴板轮询间隔
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// 剪贴板快照上限:超过则放弃保真还原,只保文本(避免为一张大图吃掉几十 MB 内存)
const SNAPSHOT_CAP: usize = 8 * 1024 * 1024;
/// macOS 虚拟键码 kVK_ANSI_C
const KEY_C: u16 = 8;

pub struct Outcome {
    pub text: String,
    /// 实际命中的路径:ax / clipboard / none
    pub path: &'static str,
    pub elapsed_ms: u128,
}

pub fn capture() -> Outcome {
    let started = Instant::now();

    if let Some(text) = ax_capture() {
        return Outcome {
            text,
            path: "ax",
            elapsed_ms: started.elapsed().as_millis(),
        };
    }

    if let Some(text) = copy_via_cmd_c() {
        return Outcome {
            text,
            path: "clipboard",
            elapsed_ms: started.elapsed().as_millis(),
        };
    }

    Outcome {
        text: String::new(),
        path: "none",
        elapsed_ms: started.elapsed().as_millis(),
    }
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
    if let Some(window) = system
        .attribute(&attr(kAXFocusedWindowAttribute))
        .ok()
        .and_then(as_element)
    {
        let _ = window.set_messaging_timeout(AX_TIMEOUT_SECS);
        candidates.push(window);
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
    None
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

/// 还原剪贴板。快照为空(超限或原本就空)时退化为「只还原文本」。
fn restore(pb: &NSPasteboard, snap: Snapshot, fallback_text: Option<String>) {
    pb.clearContents();
    if snap.is_empty() {
        if let Some(text) = fallback_text {
            let ns = NSString::from_str(&text);
            pb.setString_forType(&ns, unsafe { NSPasteboardTypeString });
        }
        return;
    }

    let mut objects = Vec::with_capacity(snap.len());
    for flavors in snap {
        let item = NSPasteboardItem::new();
        for (ty, bytes) in flavors {
            let key = NSString::from_str(&ty);
            let data = NSData::with_bytes(&bytes);
            item.setData_forType(&data, &key);
        }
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

fn copy_via_cmd_c() -> Option<String> {
    // 取词线程是 std::thread 起的,默认没有 autorelease pool;
    // 剪贴板相关调用会产出 autoreleased 对象,不兜池子会持续泄漏并刷控制台告警
    objc2::rc::autoreleasepool(|_pool| {
        let pb = NSPasteboard::generalPasteboard();
        let before = pb.changeCount();
        let saved_text = pb
            .stringForType(unsafe { NSPasteboardTypeString })
            .map(|s| s.to_string());
        let snap = snapshot(&pb);

        if !post_cmd_c() {
            return None;
        }

        let deadline = Instant::now() + COPY_TIMEOUT;
        let mut copied: Option<String> = None;
        while Instant::now() < deadline {
            if pb.changeCount() != before {
                // changeCount 已变,但目标应用可能还没写完;读到非空才算数,否则继续等
                copied = pb
                    .stringForType(unsafe { NSPasteboardTypeString })
                    .map(|s| s.to_string())
                    .filter(|s| !s.trim().is_empty());
                if copied.is_some() {
                    break;
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }

        // 只有剪贴板确实被改写才还原,避免无谓地扰动用户的剪贴板
        if pb.changeCount() != before {
            restore(&pb, snap, saved_text);
        }
        copied
    })
}
