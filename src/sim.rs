//! The iOS Simulator, through the frameworks Xcode drives it with: CoreSimulator starts apps, Apple's
//! accessibility translator reads the screen and SimulatorKit carries touches and keys. All of it is loaded
//! when a Simulator is opened: anytap itself needs no Xcode.
//!
//! The recipes for the translator's delegate and for a touch are baguette's (Apache 2.0,
//! https://github.com/tddworks/baguette).

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use block2::{Block, RcBlock};
use ictl_device::Button;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{ClassType, define_class, msg_send, sel};
use objc2_foundation::{NSArray, NSError, NSMutableDictionary, NSNumber, NSRect, NSSize, NSString, NSURL};
use tokio::time::sleep;

use crate::phone::{Result, note_failure};
use crate::screen::{Frame, Node, Screen};

const CORE_SIMULATOR: &str = "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/CoreSimulator";
const TRANSLATION: &str =
    "/System/Library/PrivateFrameworks/AccessibilityPlatformTranslation.framework/AccessibilityPlatformTranslation";
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// SimulatorKit's number for the touch screen.
const TOUCH: u32 = 0x32;
/// The one for the buttons.
const BUTTONS: u32 = 0x33;
const KEYBOARD_PAGE: u32 = 0x07;
const CONSUMER_PAGE: u32 = 0x0C;
const MENU: u64 = 0x40;
const POWER: u64 = 0x30;
const SHIFT: u64 = 0xE1;
const MOVE_EVERY: Duration = Duration::from_millis(12);
const MAX_DEPTH: usize = 60;
const SPRINGBOARD: &str = "com.apple.springboard";
/// What the on-screen keyboard's own keys are called.
const KEY_IDS: [&str; 4] = ["Return", "delete", "shift", "space"];

// MARK: - Apple's frameworks

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn mach_absolute_time() -> u64;
    fn malloc_size(p: *const c_void) -> usize;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut AnyObject;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, size: u32) -> c_int;
    fn CFRelease(what: *const c_void);
    fn xpc_dictionary_create(keys: *const c_void, values: *const c_void, count: usize) -> Xpc;
    fn xpc_dictionary_set_value(to: Xpc, key: *const c_char, value: Xpc);
    fn xpc_dictionary_set_string(to: Xpc, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_set_bool(to: Xpc, key: *const c_char, value: bool);
    fn xpc_dictionary_set_double(to: Xpc, key: *const c_char, value: f64);
    fn xpc_dictionary_set_uint64(to: Xpc, key: *const c_char, value: u64);
    fn xpc_connection_set_event_handler(connection: Xpc, handler: &Block<dyn Fn(Xpc)>);
    fn xpc_connection_resume(connection: Xpc);
    fn xpc_connection_cancel(connection: Xpc);
    fn xpc_connection_send_message(connection: Xpc, message: Xpc);
    fn xpc_connection_send_message_with_reply(connection: Xpc, message: Xpc, queue: *mut AnyObject, reply: &Block<dyn Fn(Xpc)>);
    fn xpc_get_type(object: Xpc) -> *const c_void;
    fn xpc_release(object: Xpc);
    static _xpc_type_dictionary: c_void;
}

type Xpc = *mut c_void;

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceGetWidth(surface: *const c_void) -> usize;
    fn IOSurfaceGetHeight(surface: *const c_void) -> usize;
    fn IOSurfaceGetBytesPerRow(surface: *const c_void) -> usize;
    fn IOSurfaceGetPixelFormat(surface: *const c_void) -> u32;
    fn IOSurfaceGetBaseAddress(surface: *const c_void) -> *const c_void;
    fn IOSurfaceLock(surface: *const c_void, options: u32, seed: *mut u32) -> c_int;
    fn IOSurfaceUnlock(surface: *const c_void, options: u32, seed: *mut u32) -> c_int;
}

fn load(path: &str) -> Result<*mut c_void> {
    let c = CString::new(path).map_err(|e| e.to_string())?;
    let handle = unsafe { dlopen(c.as_ptr(), 0x2 | 0x8) };
    if handle.is_null() { Err(format!("the Simulator needs Xcode: {path} could not be loaded")) } else { Ok(handle) }
}

/// The function called `name`, in what is loaded.
fn function(name: &str) -> Result<*mut c_void> {
    let c = CString::new(name).map_err(|e| e.to_string())?;
    // RTLD_DEFAULT
    let f = unsafe { dlsym(-2isize as *mut c_void, c.as_ptr()) };
    if f.is_null() { Err(format!("this Xcode's Simulator has no {name}")) } else { Ok(f) }
}

fn class(name: &str) -> Result<&'static AnyClass> {
    let c = CString::new(name).map_err(|e| e.to_string())?;
    AnyClass::get(&c).ok_or(format!("this Xcode's Simulator has no {name}"))
}

/// Xcode's Developer folder.
pub fn developer_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("DEVELOPER_DIR").map(PathBuf::from).filter(|d| simulator_kit(d).is_some()) {
        return Ok(dir);
    }
    let said = std::process::Command::new("/usr/bin/xcode-select").arg("-p").output().map_err(|e| e.to_string())?;
    let chosen = PathBuf::from(String::from_utf8_lossy(&said.stdout).trim());
    let apps = std::fs::read_dir("/Applications").into_iter().flatten().flatten().map(|e| e.path());
    let mut apps: Vec<_> = apps.filter(|p| p.to_string_lossy().contains("/Xcode")).map(|p| p.join("Contents/Developer")).collect();
    apps.sort();
    std::iter::once(chosen).chain(apps).find(|d| simulator_kit(d).is_some()).ok_or("the Simulator needs Xcode".into())
}

fn simulator_kit(developer: &Path) -> Option<PathBuf> {
    ["Library/PrivateFrameworks", "../SharedFrameworks"]
        .iter()
        .map(|d| developer.join(d).join("SimulatorKit.framework/SimulatorKit"))
        .find(|p| p.is_file())
}

/// Whether this Mac has Simulators at all.
pub fn present() -> bool {
    Path::new(CORE_SIMULATOR).parent().is_some_and(Path::is_dir) && developer_dir().is_ok()
}

// MARK: - The translator's delegate

/// The Simulator the helper drives; a helper has one.
static DEVICE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// What answers the translator's questions: made once, never freed.
static ANSWERS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type Answers = dyn Fn(*mut AnyObject) -> *mut AnyObject;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "AnytapTranslationDelegate"]
    struct Delegate;

    impl Delegate {
        #[unsafe(method(accessibilityTranslationDelegateBridgeCallbackWithToken:))]
        fn callback(&self, _token: *mut AnyObject) -> *mut AnyObject {
            ANSWERS.load(Ordering::Acquire).cast()
        }

        #[unsafe(method(accessibilityTranslationConvertPlatformFrameToSystem:withToken:))]
        fn convert(&self, rect: NSRect, _token: *mut AnyObject) -> NSRect {
            rect
        }

        #[unsafe(method(accessibilityTranslationRootParentWithToken:))]
        fn root(&self, _token: *mut AnyObject) -> *mut AnyObject {
            std::ptr::null_mut()
        }
    }
);

/// What crosses from the queue an answer comes on.
struct Sent(Option<Retained<AnyObject>>);
// The object is only used by the one who receives it.
unsafe impl Send for Sent {}

/// One question to the Simulator's accessibility server.
fn asked(request: *mut AnyObject) -> Option<Retained<AnyObject>> {
    let device = DEVICE.load(Ordering::Acquire);
    if device.is_null() || request.is_null() {
        return None;
    }
    let (give, take) = mpsc::channel();
    let done = RcBlock::new(move |response: *mut AnyObject| {
        let _ = give.send(Sent(unsafe { Retained::retain(response) }));
    });
    unsafe {
        let queue = dispatch_get_global_queue(0, 0);
        let _: () = msg_send![device, sendAccessibilityRequestAsync: request, completionQueue: queue, completionHandler: &*done];
    }
    take.recv_timeout(ANSWER_WAIT).ok().and_then(|s| s.0)
}

fn empty_answer() -> *mut AnyObject {
    match class("AXPTranslatorResponse") {
        Ok(c) => unsafe { msg_send![c, emptyResponse] },
        Err(_) => std::ptr::null_mut(),
    }
}

fn translator() -> Result<Retained<AnyObject>> {
    load(TRANSLATION)?;
    let shared: Option<Retained<AnyObject>> = unsafe { msg_send![class("AXPTranslator")?, sharedInstance] };
    let shared = shared.ok_or("macOS's accessibility translator is not there")?;
    let answers: RcBlock<Answers> = RcBlock::new(|request: *mut AnyObject| match asked(request) {
        Some(response) => Retained::autorelease_ptr(response),
        None => empty_answer(),
    });
    ANSWERS.store(RcBlock::into_raw(answers).cast(), Ordering::Release);
    let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::class(), new] };
    unsafe {
        let _: () = msg_send![&*shared, setBridgeTokenDelegate: &*delegate];
    }
    // The translator does not keep it.
    std::mem::forget(delegate);
    Ok(shared)
}

/// Every question about an element goes to the Simulator its token names.
fn stamp(element: &AnyObject, token: &NSString) {
    unsafe {
        let translation: *mut AnyObject = msg_send![element, translation];
        if !translation.is_null() {
            let _: () = msg_send![translation, setBridgeDelegateToken: token];
        }
    }
}

fn string(o: *mut AnyObject) -> String {
    if o.is_null() {
        return String::new();
    }
    let o = unsafe { &*o };
    if let Some(s) = o.downcast_ref::<NSString>() {
        return s.to_string();
    }
    o.downcast_ref::<NSNumber>().map(|n| n.stringValue().to_string()).unwrap_or_default()
}

/// One element as the translator tells it.
#[derive(Debug, Default, Clone)]
struct Seen {
    role: String,
    subrole: String,
    label: String,
    id: String,
    value: String,
    placeholder: String,
    enabled: bool,
    focused: bool,
    frame: Frame,
    parent: Option<usize>,
}

fn seen(e: &AnyObject, parent: Option<usize>) -> Seen {
    unsafe {
        let r: NSRect = msg_send![e, accessibilityFrame];
        let text = |s: &NSString| -> String { string(msg_send![e, accessibilityAttributeValue: s]) };
        let role = string(msg_send![e, accessibilityRole]);
        let field = role.starts_with("AXText") || role == "AXComboBox";
        Seen {
            subrole: string(msg_send![e, accessibilitySubrole]),
            label: string(msg_send![e, accessibilityLabel]),
            id: string(msg_send![e, accessibilityIdentifier]),
            value: string(msg_send![e, accessibilityValue]),
            placeholder: if field { text(&NSString::from_str("AXPlaceholderValue")) } else { String::new() },
            enabled: {
                let on: Bool = msg_send![e, isAccessibilityEnabled];
                on.as_bool()
            },
            focused: field && text(&NSString::from_str("AXFocused")) == "1",
            frame: Frame { x: r.origin.x, y: r.origin.y, w: r.size.width, h: r.size.height },
            role,
            parent,
        }
    }
}

fn walk(e: &AnyObject, parent: Option<usize>, depth: usize, token: &NSString, into: &mut Vec<Seen>) {
    stamp(e, token);
    let me = into.len();
    into.push(seen(e, parent));
    if depth >= MAX_DEPTH {
        return;
    }
    let children: *mut AnyObject = unsafe { msg_send![e, accessibilityChildren] };
    if children.is_null() {
        return;
    }
    let Some(children) = (unsafe { &*children }).downcast_ref::<NSArray>() else { return };
    for child in children.to_vec() {
        walk(&child, Some(me), depth + 1, token, into);
    }
}

/// The text fields, and what is in them; whether the caret is there.
fn fields(e: &AnyObject, depth: usize, token: &NSString, into: &mut Vec<(Retained<AnyObject>, String, bool)>) {
    stamp(e, token);
    let s = seen(e, None);
    if s.role.starts_with("AXText") {
        let has = if s.value == s.placeholder { String::new() } else { s.value };
        into.extend(unsafe { Retained::retain(std::ptr::from_ref(e).cast_mut()) }.map(|e| (e, has, s.focused)));
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let children: *mut AnyObject = unsafe { msg_send![e, accessibilityChildren] };
    for child in unsafe { children.as_ref() }.and_then(|c| c.downcast_ref::<NSArray>()).map(|c| c.to_vec()).unwrap_or_default() {
        fields(&child, depth + 1, token, into);
    }
}

// MARK: - The screen

fn clean(s: &str) -> String {
    s.chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect()
}

/// The flow engine's name for an element, and XCUITest's.
fn kind(s: &Seen) -> (&'static str, &'static str) {
    let both = |k| (k, k);
    match (s.role.as_str(), s.subrole.as_str()) {
        ("AXApplication", _) => both("Application"),
        ("AXWindow", _) => both("Window"),
        ("AXButton", _) if KEY_IDS.contains(&s.id.as_str()) => ("Button", "Key"),
        (_, "AXSwitch" | "AXToggle") | ("AXCheckBox" | "AXSwitch", _) => both("Switch"),
        ("AXRadioButton", _) => both("RadioButton"),
        ("AXButton" | "AXPopUpButton" | "AXMenuButton" | "AXMenuItem", _) => both("Button"),
        (_, "AXSearchField") => both("SearchField"),
        (_, "AXSecureTextField") => both("SecureTextField"),
        ("AXTextField" | "AXComboBox", _) => both("TextField"),
        ("AXTextArea", _) => both("TextView"),
        ("AXStaticText" | "AXHeading", _) => both("StaticText"),
        ("AXImage", _) => both("Image"),
        ("AXLink", _) => both("Link"),
        // A list's scroll bar is one too.
        ("AXSlider", _) if !s.label.contains("scroll bar") => both("Slider"),
        ("AXCell" | "AXRow", _) => both("Cell"),
        ("AXSheet" | "AXDialog", _) => both("Alert"),
        ("AXTabGroup", _) => ("Other", "TabBar"),
        ("AXToolbar", _) => ("Other", "Toolbar"),
        _ => both("Other"),
    }
}

fn screen(seen: &[Seen], pid: i32, springboard: bool) -> Screen {
    let bounds = seen.first().map(|s| s.frame).unwrap_or_default();
    let mut screen = Screen { bounds, pid: pid.into(), springboard, complete: !seen.is_empty(), ..Default::default() };
    // While SpringBoard asks something, its whole tree is the question and the app's is gone.
    let asks = springboard && seen.iter().any(|s| kind(s).0 == "Alert");
    let mut cells: Vec<Option<Frame>> = Vec::with_capacity(seen.len());
    for s in seen {
        let (kind, raw) = kind(s);
        let cell = if kind == "Cell" { Some(s.frame) } else { s.parent.and_then(|p| cells[p]) };
        cells.push(cell);
        let field = matches!(kind, "TextField" | "SecureTextField" | "SearchField" | "TextView");
        // An empty field says its placeholder as its value.
        let value = if field && s.value == s.placeholder { String::new() } else { clean(&s.value) };
        screen.nodes.push(Node {
            label: clean(&s.label).trim().to_owned(),
            kind,
            raw,
            id: clean(&s.id),
            value,
            placeholder: clean(&s.placeholder),
            enabled: s.enabled,
            focused: s.focused,
            frame: s.frame,
            cell,
            parent: s.parent,
            overlay: asks,
        });
    }
    screen
}

// MARK: - Touches and keys

/// SimulatorKit's message struct: its first field says how long it is; the rest is SimulatorKit's business.
#[repr(C)]
struct Message([u8; 0]);

unsafe impl RefEncode for Message {
    // Checked only in a debug build, where it would name every field of every event.
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("IndigoHIDMessageStruct", &[]));
}

type Parent = unsafe extern "C" fn(*const c_void, u64, u32, u32, u32, u32, u32, f64, f64, f64, f64, f64, bool, bool, u32) -> *mut c_void;
type Finger = unsafe extern "C" fn(*const c_void, u64, u32, u32, u32, f64, f64, f64, f64, f64, bool, bool, u32) -> *mut c_void;
type Append = unsafe extern "C" fn(*mut c_void, *mut c_void, u32);
type Wrap = unsafe extern "C" fn(*mut c_void) -> *mut Message;
type Arbitrary = unsafe extern "C" fn(u32, u32, u32, u32) -> *mut Message;
type ForButton = unsafe extern "C" fn(u32, u32, u32) -> *mut Message;
type Create = unsafe extern "C" fn() -> *mut Message;

/// How touches and keys reach a Simulator before Xcode 27.
struct Legacy {
    client: Retained<AnyObject>,
    parent: Parent,
    finger: Finger,
    append: Append,
    wrap: Wrap,
    arbitrary: Arbitrary,
    button: ForButton,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Down,
    Move,
    Up,
}

/// The edge of the screen a touch begins at: what makes it a system gesture.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Edge {
    None,
    Top,
    Left,
    Bottom,
    Right,
}

impl Edge {
    fn at((x, y): (f64, f64)) -> Self {
        if y > 0.985 {
            Edge::Bottom
        } else if y < 0.004 {
            Edge::Top
        } else if x < 0.004 {
            Edge::Left
        } else if x > 0.996 {
            Edge::Right
        } else {
            Edge::None
        }
    }

    /// As SimulatorKit's message carries it.
    fn bit(self) -> u8 {
        match self {
            Edge::None => 0x00,
            Edge::Top => 0x08,
            Edge::Left => 0x02,
            Edge::Bottom => 0x01,
            Edge::Right => 0x04,
        }
    }
}

impl Legacy {
    fn open(device: &AnyObject) -> Result<Self> {
        let kit = simulator_kit(&developer_dir()?).ok_or("the Simulator needs Xcode")?;
        load(&kit.to_string_lossy())?;
        let class = class("_TtC12SimulatorKit24SimDeviceLegacyHIDClient")?;
        let client: Option<Retained<AnyObject>> = unsafe {
            let made: objc2::rc::Allocated<AnyObject> = msg_send![class, alloc];
            msg_send![made, initWithDevice: device, error: std::ptr::null_mut::<*mut NSError>()]
        };
        let client = client.ok_or("the Simulator takes no touches (is it booted?)")?;
        let hid = unsafe {
            Legacy {
                client,
                parent: std::mem::transmute::<*mut c_void, Parent>(function("IOHIDEventCreateDigitizerEvent")?),
                finger: std::mem::transmute::<*mut c_void, Finger>(function("IOHIDEventCreateDigitizerFingerEvent")?),
                append: std::mem::transmute::<*mut c_void, Append>(function("IOHIDEventAppendEvent")?),
                wrap: std::mem::transmute::<*mut c_void, Wrap>(function("IndigoHIDMessageForTrackpadEventFromHIDEventRef")?),
                arbitrary: std::mem::transmute::<*mut c_void, Arbitrary>(function("IndigoHIDMessageForHIDArbitrary")?),
                button: std::mem::transmute::<*mut c_void, ForButton>(function("IndigoHIDMessageForButton")?),
            }
        };
        for service in ["IndigoHIDMessageToCreatePointerService", "IndigoHIDMessageToCreateMouseService"] {
            if let Ok(f) = function(service) {
                let make = unsafe { std::mem::transmute::<*mut c_void, Create>(f) };
                hid.send(unsafe { make() })?;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(hid)
    }

    /// Sends `message`, which SimulatorKit frees, and waits until it is on its way.
    fn send(&self, message: *mut Message) -> Result<()> {
        if message.is_null() {
            return Err("the Simulator did not take the touch".into());
        }
        let (give, take) = mpsc::channel();
        let done = RcBlock::new(move |error: *mut AnyObject| {
            let _ = give.send(error.is_null());
        });
        let done: &Block<dyn Fn(*mut AnyObject)> = &done;
        unsafe {
            let queue = dispatch_get_global_queue(0, 0);
            let _: () = msg_send![&*self.client, sendWithMessage: message, freeWhenDone: Bool::YES, completionQueue: queue, completion: done];
        }
        match take.recv_timeout(ANSWER_WAIT) {
            Ok(true) => Ok(()),
            _ => {
                note_failure();
                Err("the Simulator did not take the touch".into())
            }
        }
    }

    /// `at` is a part of the screen: 0 to 1 each way.
    fn touch(&self, id: u32, at: (f64, f64), phase: Phase, edge: Edge) -> Result<()> {
        let edge = edge.bit();
        // range | touch | position; a lift has no range
        let mask = if phase == Phase::Up { 0x06 } else { 0x07 };
        let down = phase != Phase::Up;
        let none = std::ptr::null();
        let message = unsafe {
            let now = mach_absolute_time();
            let parent = (self.parent)(none, now, 2, 0, id, mask, 0, at.0, at.1, 0.0, 0.0, 0.0, down, down, 0);
            let finger = (self.finger)(none, now, 1, id, mask, at.0, at.1, 0.0, 0.0, 0.0, down, down, 0);
            if parent.is_null() || finger.is_null() {
                return Err("macOS made no touch".into());
            }
            (self.append)(parent, finger, 0);
            let message = (self.wrap)(parent);
            CFRelease(finger);
            CFRelease(parent);
            if !message.is_null() {
                // The two records the wrapper leaves without a target and an edge.
                let size = malloc_size(message.cast());
                for record in [0, 0xA0] {
                    if 0x6C + record + 4 <= size {
                        let at = message.cast::<u8>().add(record);
                        at.add(0x6C).cast::<u32>().write_unaligned(TOUCH);
                        at.add(0x3A).write(if edge == 0 { 0 } else { 0x04 });
                        at.add(0x3B).write(edge);
                    }
                }
            }
            message
        };
        self.send(message)
    }

    fn usage(&self, page: u32, usage: u64, down: bool) -> Result<()> {
        let operation = if down { 1 } else { 2 };
        let message = match (page, usage) {
            (CONSUMER_PAGE, MENU) => unsafe { (self.button)(0, operation, BUTTONS) },
            (CONSUMER_PAGE, POWER) => unsafe { (self.button)(1, operation, BUTTONS) },
            _ => unsafe { (self.arbitrary)(TOUCH, page, usage as u32, operation) },
        };
        self.send(message)
    }
}

/// The service in the Simulator that takes touches and keys since Xcode 27, which drops SimulatorKit's. Its
/// messages are as Meta's idb has them (MIT, https://github.com/facebook/idb).
struct Service {
    connection: Xpc,
    /// The service went away: what it held (a finger down) is gone.
    gone: Arc<AtomicBool>,
}

const SERVICE: &str = "com.apple.coredevice.feature.remote.hid.digitizer";
const SERVICE_TRIES: u32 = 4;

impl Drop for Service {
    fn drop(&mut self) {
        unsafe {
            xpc_connection_cancel(self.connection);
            xpc_release(self.connection);
        }
    }
}

/// A dictionary an event's fields are put in.
struct Fields(Xpc);

impl Fields {
    fn new() -> Self {
        Fields(unsafe { xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0) })
    }

    fn number(self, key: &std::ffi::CStr, value: u64) -> Self {
        unsafe { xpc_dictionary_set_uint64(self.0, key.as_ptr(), value) };
        self
    }

    fn part(self, key: &std::ffi::CStr, value: f64) -> Self {
        unsafe { xpc_dictionary_set_double(self.0, key.as_ptr(), value) };
        self
    }

    fn inner(self, key: &std::ffi::CStr, value: Fields) -> Self {
        unsafe { xpc_dictionary_set_value(self.0, key.as_ptr(), value.0) };
        self
    }

    fn text(self, key: &std::ffi::CStr, value: &str) -> Self {
        let value = CString::new(value).unwrap_or_default();
        unsafe { xpc_dictionary_set_string(self.0, key.as_ptr(), value.as_ptr()) };
        self
    }

    fn flag(self, key: &std::ffi::CStr, value: bool) -> Self {
        unsafe { xpc_dictionary_set_bool(self.0, key.as_ptr(), value) };
        self
    }

    fn message(self, kind: &str, barrier: bool) -> Self {
        Fields::new().text(c"messageType", kind).flag(c"isBarrier", barrier).text(c"featureIdentifier", SERVICE).inner(c"payload", self)
    }
}

impl Drop for Fields {
    fn drop(&mut self) {
        unsafe { xpc_release(self.0) };
    }
}

fn key_event(usage: u64, down: bool) -> Fields {
    Fields::new().number(c"usageCode", usage).number(c"state", if down { 1 } else { 2 })
}

impl Service {
    /// `None`: this Xcode's Simulators have no such service.
    async fn open(device: &AnyObject) -> Result<Option<Self>> {
        for attempt in 1.. {
            let Some(service) = Self::connect(device) else { return Ok(None) };
            // Connecting always works; only an answer says someone is there. One that just booted may take a while.
            if service.answers().await {
                sleep(Duration::from_millis(200)).await;
                return Ok(Some(service));
            }
            if attempt >= SERVICE_TRIES || crate::stopping() {
                break;
            }
            sleep(Duration::from_secs(3)).await;
        }
        note_failure();
        Err("the Simulator takes no touches yet (is it still starting?)".into())
    }

    fn connect(device: &AnyObject) -> Option<Self> {
        type Endpoint = unsafe extern "C" fn(u32, u64, u64) -> Xpc;
        type Connection = unsafe extern "C" fn(Xpc) -> Xpc;
        type Enable = unsafe extern "C" fn(Xpc);
        unsafe {
            let endpoint = std::mem::transmute::<*mut c_void, Endpoint>(function("xpc_endpoint_create_mach_port_4sim").ok()?);
            let connection = std::mem::transmute::<*mut c_void, Connection>(function("xpc_connection_create_from_endpoint").ok()?);
            let enable = std::mem::transmute::<*mut c_void, Enable>(function("xpc_connection_enable_sim2host_4sim").ok()?);
            let name = NSString::from_str(SERVICE);
            let port: u32 = msg_send![device, lookup: &*name, error: std::ptr::null_mut::<*mut NSError>()];
            if port == 0 {
                return None;
            }
            let endpoint = endpoint(port, 0, 0);
            if endpoint.is_null() {
                return None;
            }
            let made = connection(endpoint);
            xpc_release(endpoint);
            if made.is_null() {
                return None;
            }
            enable(made);
            let gone = Arc::new(AtomicBool::new(false));
            let seen = gone.clone();
            // Only errors come unasked.
            let handler = RcBlock::new(move |_: Xpc| seen.store(true, Ordering::Relaxed));
            xpc_connection_set_event_handler(made, &handler);
            xpc_connection_resume(made);
            Some(Service { connection: made, gone })
        }
    }

    async fn answers(&self) -> bool {
        let (give, take) = mpsc::channel();
        let reply = RcBlock::new(move |answer: Xpc| {
            let _ = give.send(unsafe { xpc_get_type(answer) } == &raw const _xpc_type_dictionary);
        });
        // Usage 0 is no key at all.
        let message = key_event(0, false).message("IndigoKeyboardButtonEvent", true);
        unsafe { xpc_connection_send_message_with_reply(self.connection, message.0, dispatch_get_global_queue(0, 0), &reply) };
        take.recv_timeout(Duration::from_secs(4)).unwrap_or(false)
    }

    fn send(&self, kind: &str, event: Fields) -> Result<()> {
        if self.gone.load(Ordering::Relaxed) {
            note_failure();
            return Err("the Simulator dropped the touch".into());
        }
        unsafe { xpc_connection_send_message(self.connection, event.message(kind, false).0) };
        Ok(())
    }

    fn touch(&self, at: (f64, f64), phase: Phase, edge: Edge) -> Result<()> {
        let point = Fields::new().part(c"x", at.0).part(c"y", at.1);
        let event = Fields::new().inner(c"pointOne", point).number(c"eventType", phase as u64).number(c"edge", edge as u64).number(c"target", 0);
        self.send("IndigoDigitizerEvent", event)
    }

    fn usage(&self, page: u32, usage: u64, down: bool) -> Result<()> {
        if page == KEYBOARD_PAGE {
            return self.send("IndigoKeyboardButtonEvent", key_event(usage, down));
        }
        self.send("IndigoButtonEvent", key_event(usage, down).number(c"usagePage", page.into()))
    }
}

/// What carries touches and keys to the Simulator.
enum Hid {
    Service(Service),
    Legacy(Legacy, u32),
}

impl Hid {
    async fn open(device: &AnyObject) -> Result<Self> {
        Ok(match Service::open(device).await? {
            Some(service) => Hid::Service(service),
            None => Hid::Legacy(Legacy::open(device)?, 0),
        })
    }

    fn touch(&self, at: (f64, f64), phase: Phase, edge: Edge) -> Result<()> {
        match self {
            Hid::Service(s) => s.touch(at, phase, edge),
            Hid::Legacy(l, finger) => l.touch(*finger, at, phase, edge),
        }
    }

    /// A finger: down, held, moved over `seconds`, lifted.
    async fn stroke(&mut self, from: (f64, f64), to: (f64, f64), hold: Duration, seconds: f64) -> Result<()> {
        if let Hid::Legacy(_, finger) = self {
            *finger = finger.wrapping_add(1).max(1);
        }
        let edge = Edge::at(from);
        let mut at = from;
        let mut moved = self.touch(from, Phase::Down, edge);
        if moved.is_ok() {
            sleep(hold).await;
            let began = Instant::now();
            while from != to && moved.is_ok() {
                let part = (began.elapsed().as_secs_f64() / seconds.max(0.02)).min(1.0);
                at = (from.0 + (to.0 - from.0) * part, from.1 + (to.1 - from.1) * part);
                moved = self.touch(at, Phase::Move, edge);
                if part >= 1.0 {
                    break;
                }
                sleep(MOVE_EVERY).await;
            }
        }
        // A finger that went down is always lifted.
        let lifted = self.touch(at, Phase::Up, edge);
        moved.and(lifted)
    }

    async fn press(&self, page: u32, usage: u64, held: &[u64], seconds: f64) -> Result<()> {
        let send = |page, usage, down| match self {
            Hid::Service(s) => s.usage(page, usage, down),
            Hid::Legacy(l, _) => l.usage(page, usage, down),
        };
        let mut r = Ok(());
        for key in held {
            r = r.and(send(KEYBOARD_PAGE, *key, true));
        }
        if r.is_ok() {
            r = send(page, usage, true);
            sleep(Duration::from_secs_f64(seconds)).await;
            r = send(page, usage, false).and(r);
        }
        for key in held.iter().rev() {
            r = send(KEYBOARD_PAGE, *key, false).and(r);
        }
        r
    }
}

const BGRA: u32 = 0x4247_5241;

fn png_of(surface: &Retained<AnyObject>) -> Option<Vec<u8>> {
    let raw = Retained::as_ptr(surface).cast::<c_void>();
    let mut rgb = Vec::new();
    let (wide, high);
    unsafe {
        (wide, high) = (IOSurfaceGetWidth(raw), IOSurfaceGetHeight(raw));
        if IOSurfaceGetPixelFormat(raw) != BGRA || IOSurfaceLock(raw, 1, std::ptr::null_mut()) != 0 {
            return None;
        }
        let (base, row) = (IOSurfaceGetBaseAddress(raw).cast::<u8>(), IOSurfaceGetBytesPerRow(raw));
        if !base.is_null() && row >= wide * 4 {
            rgb.reserve(wide * high * 3);
            for y in 0..high {
                for pixel in std::slice::from_raw_parts(base.add(y * row), wide * 4).chunks_exact(4) {
                    rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                }
            }
        }
        IOSurfaceUnlock(raw, 1, std::ptr::null_mut());
    }
    if rgb.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, wide as u32, high as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    Some(out)
}

// MARK: - The phone

pub struct Simulator {
    udid: String,
    device: Retained<AnyObject>,
    translator: Retained<AnyObject>,
    /// Reads so far: the translator keeps what it read for a token, so each read has its own.
    reads: u64,
    hid: Option<Hid>,
    size: Option<Frame>,
    /// Wider than tall as it is made.
    wide: bool,
    /// The main display, in pixels.
    pixels: (usize, usize),
    /// Whose process each number is.
    bundles: HashMap<i32, String>,
    log: Option<PathBuf>,
}

/// What lets an app's elements be read; off, each app has to be woken by a client inside the Simulator.
const READABLE: [&str; 2] = ["com.apple.Accessibility", "ApplicationAccessibilityEnabled"];
const READABLE_CHANGED: &str = "com.apple.accessibility.cache.ax";

/// The booted Simulators: id, name, iOS.
pub fn list() -> Vec<(String, String, String)> {
    let said = std::process::Command::new("/usr/bin/xcrun").args(["simctl", "list", "devices", "booted", "-j"]).stderr(Stdio::null()).output();
    let Ok(said) = said else { return Vec::new() };
    booted(&serde_json::from_slice(&said.stdout).unwrap_or_default())
}

fn booted(list: &serde_json::Value) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for (runtime, devices) in list["devices"].as_object().into_iter().flatten() {
        // "com.apple.CoreSimulator.SimRuntime.iOS-27-1"
        let Some(os) = runtime.rsplit('.').next().and_then(|r| r.strip_prefix("iOS-")) else { continue };
        for d in devices.as_array().into_iter().flatten().filter(|d| d["state"] == "Booted") {
            let text = |k: &str| d[k].as_str().unwrap_or_default().to_owned();
            found.push((text("udid"), text("name"), os.replace('-', ".")));
        }
    }
    found
}

fn said(error: *mut NSError) -> String {
    if error.is_null() { "no reason given".into() } else { unsafe { (*error).localizedDescription() }.to_string() }
}

impl Simulator {
    pub async fn open(udid: &str) -> Result<Self> {
        load(CORE_SIMULATOR)?;
        let developer = NSString::from_str(&developer_dir()?.to_string_lossy());
        let device = autoreleasepool(|_| -> Result<Retained<AnyObject>> {
            unsafe {
                let mut error: *mut NSError = std::ptr::null_mut();
                let context: Option<Retained<AnyObject>> =
                    msg_send![class("SimServiceContext")?, sharedServiceContextForDeveloperDir: &*developer, error: &mut error];
                let context = context.ok_or_else(|| format!("Xcode's Simulators cannot be reached: {}", said(error)))?;
                let set: Option<Retained<AnyObject>> = msg_send![&*context, defaultDeviceSetWithError: &mut error];
                let set = set.ok_or_else(|| format!("Xcode's Simulators cannot be listed: {}", said(error)))?;
                let all: Retained<NSArray> = msg_send![&*set, devices];
                all.to_vec()
                    .into_iter()
                    .find(|d| {
                        let id: Retained<AnyObject> = msg_send![&**d, UDID];
                        string(msg_send![&*id, UUIDString]) == udid
                    })
                    .ok_or(format!("no Simulator {udid}"))
            }
        })?;
        DEVICE.store(Retained::as_ptr(&device).cast_mut(), Ordering::Release);
        let state = string(unsafe { msg_send![&*device, stateString] });
        if state != "Booted" {
            return Err(format!("the Simulator is not booted ({state})"));
        }
        let made: NSSize = unsafe {
            let kind: Retained<AnyObject> = msg_send![&*device, deviceType];
            msg_send![&*kind, mainScreenSize]
        };
        let simulator = Simulator {
            udid: udid.to_owned(),
            device,
            translator: translator()?,
            reads: 0,
            hid: None,
            size: None,
            wide: made.width > made.height,
            pixels: (made.width as usize, made.height as usize),
            bundles: HashMap::new(),
            log: None,
        };
        simulator.make_readable().await;
        Ok(simulator)
    }

    async fn make_readable(&self) {
        let [domain, key] = READABLE;
        let udid = self.udid.clone();
        let now = self.simctl(&["spawn", &udid, "defaults", "read", domain, key]).await.unwrap_or_default();
        if now.starts_with(b"1") {
            return;
        }
        let _ = self.simctl(&["spawn", &udid, "defaults", "write", domain, key, "-bool", "true"]).await;
        let _ = self.simctl(&["spawn", &udid, "notifyutil", "-p", READABLE_CHANGED]).await;
    }

    pub async fn close(&mut self) {
        self.hid = None;
    }

    pub async fn refresh(&mut self) {}

    /// A Simulator's screen stays on.
    pub async fn keep_awake(&mut self) {}

    async fn simctl(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = tokio::process::Command::new("/usr/bin/xcrun").arg("simctl").args(args).stdin(Stdio::null()).output().await;
        let out = out.map_err(|e| format!("simctl could not run: {e}"))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let said = String::from_utf8_lossy(&out.stderr).trim().lines().last().unwrap_or("it failed").to_owned();
        Err(format!("simctl {}: {said}", args.first().unwrap_or(&"")))
    }

    // MARK: Reading

    /// What the app in front answers with; `None` while it starts.
    fn front(&mut self) -> Option<(Retained<AnyObject>, Retained<NSString>)> {
        self.reads += 1;
        let token = NSString::from_str(&format!("anytap-{}", self.reads));
        let app: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*self.translator, frontmostApplicationWithDisplayId: 0u32, bridgeDelegateToken: &*token] };
        app.map(|app| (app, token))
    }

    fn look(&mut self) -> (i32, Vec<Seen>) {
        autoreleasepool(|_| {
            let Some((front, token)) = self.front() else { return (0, Vec::new()) };
            unsafe {
                let pid: c_int = msg_send![&*front, pid];
                let _: () = msg_send![&*front, setBridgeDelegateToken: &*token];
                let root: Option<Retained<AnyObject>> = msg_send![&*self.translator, macPlatformElementFromTranslation: &*front];
                let mut all = Vec::new();
                if let Some(root) = root {
                    walk(&root, None, 0, &token, &mut all);
                }
                (pid, all)
            }
        })
    }

    pub async fn read(&mut self) -> Result<Screen> {
        let began = Instant::now();
        loop {
            let (pid, seen) = self.look();
            if seen.len() > 1 {
                let springboard = self.bundle_of(pid) == SPRINGBOARD;
                self.size = Some(seen[0].frame);
                return Ok(screen(&seen, pid, springboard));
            }
            if began.elapsed() > ANSWER_WAIT || crate::stopping() {
                note_failure();
                return Err("the Simulator's screen cannot be read (is it still starting?)".into());
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    /// The app a process is, by the bundle it runs from.
    fn bundle_of(&mut self, pid: i32) -> String {
        if let Some(known) = self.bundles.get(&pid) {
            return known.clone();
        }
        let mut path = vec![0u8; 4096];
        let n = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), 4096) };
        let path = String::from_utf8_lossy(&path[..n.max(0) as usize]).into_owned();
        let id = Path::new(&path)
            .parent()
            .and_then(|app| plist::Value::from_file(app.join("Info.plist")).ok())
            .and_then(|p| p.as_dictionary()?.get("CFBundleIdentifier")?.as_string().map(str::to_owned))
            .unwrap_or_default();
        self.bundles.insert(pid, id.clone());
        id
    }

    pub async fn frontmost(&mut self) -> Result<i64> {
        Ok(autoreleasepool(|_| {
            self.front().map_or(0, |(f, _)| {
                let pid: c_int = unsafe { msg_send![&*f, pid] };
                i64::from(pid)
            })
        }))
    }

    pub async fn pids(&mut self, bundle: &str) -> Result<Vec<u64>> {
        let front = self.frontmost().await? as i32;
        Ok(if front > 0 && self.bundle_of(front) == bundle { vec![front as u64] } else { Vec::new() })
    }

    pub async fn screenshot(&mut self) -> Result<Vec<u8>> {
        if let Some(png) = self.picture() {
            return Ok(png);
        }
        let file = crate::cli::cache().join(format!("{}-{}.png", crate::cli::file_name(&self.udid), std::process::id()));
        let path = file.to_string_lossy().into_owned();
        let taken = self.simctl(&["io", &self.udid, "screenshot", "--type=png", &path]).await;
        let png = std::fs::read(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        taken?;
        if png.is_empty() { Err("the Simulator gave no picture".into()) } else { Ok(png) }
    }

    /// What the Simulator's main display shows, as a PNG.
    fn picture(&self) -> Option<Vec<u8>> {
        let surface = autoreleasepool(|_| {
            let found = objc2::exception::catch(std::panic::AssertUnwindSafe(|| self.surface()));
            found.ok().flatten()
        })?;
        png_of(&surface)
    }

    fn surface(&self) -> Option<Retained<AnyObject>> {
        unsafe {
            let io: Option<Retained<AnyObject>> = msg_send![&*self.device, io];
            let ports: Option<Retained<NSArray<AnyObject>>> = msg_send![&*io?, ioPorts];
            for port in ports?.to_vec() {
                let has: Bool = msg_send![&*port, respondsToSelector: sel!(descriptor)];
                if !has.as_bool() {
                    continue;
                }
                let descriptor: Option<Retained<AnyObject>> = msg_send![&*port, descriptor];
                let Some(descriptor) = descriptor else { continue };
                let shows: Bool = msg_send![&*descriptor, respondsToSelector: sel!(framebufferSurface)];
                if !shows.as_bool() {
                    continue;
                }
                let surface: Option<Retained<AnyObject>> = msg_send![&*descriptor, framebufferSurface];
                let Some(surface) = surface else { continue };
                let raw = Retained::as_ptr(&surface).cast::<c_void>();
                if (IOSurfaceGetWidth(raw), IOSurfaceGetHeight(raw)) == self.pixels {
                    return Some(surface);
                }
            }
            None
        }
    }

    // MARK: Touching

    async fn hid(&mut self) -> Result<&mut Hid> {
        if matches!(&self.hid, Some(Hid::Service(s)) if s.gone.load(Ordering::Relaxed)) {
            self.hid = None;
        }
        if self.hid.is_none() {
            self.hid = Some(Hid::open(&self.device).await?);
        }
        Ok(self.hid.as_mut().expect("just opened"))
    }

    /// Points as parts of the screen.
    async fn part(&mut self, (x, y): (f64, f64)) -> Result<(f64, f64)> {
        let size = match self.size {
            Some(s) => s,
            None => self.read().await?.bounds,
        };
        if size.w <= 0.0 || size.h <= 0.0 {
            return Err("the Simulator did not say how large its screen is".into());
        }
        if size.w > size.h && !self.wide {
            return Err("a turned Simulator takes no touches here: use `anytap simulator`".into());
        }
        Ok(((x / size.w).clamp(0.0, 1.0), (y / size.h).clamp(0.0, 1.0)))
    }

    async fn stroke(&mut self, from: (f64, f64), to: (f64, f64), hold: Duration, seconds: f64) -> Result<()> {
        let (from, to) = (self.part(from).await?, self.part(to).await?);
        self.hid().await?.stroke(from, to, hold, seconds).await
    }

    pub async fn tap(&mut self, p: (f64, f64)) -> Result<()> {
        self.stroke(p, p, Duration::from_millis(50), 0.0).await
    }

    pub async fn double_tap(&mut self, p: (f64, f64)) -> Result<()> {
        self.tap(p).await?;
        sleep(Duration::from_millis(80)).await;
        self.tap(p).await
    }

    pub async fn long_press(&mut self, p: (f64, f64), seconds: f64) -> Result<()> {
        self.stroke(p, p, Duration::from_secs_f64(seconds.clamp(0.0, 10.0)), 0.0).await
    }

    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        self.stroke(from, to, Duration::from_secs_f64(hold.clamp(0.0, 5.0)), seconds.clamp(0.02, 5.0)).await
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        if text.chars().any(|c| ictl_device::hid::ascii_to_usage(c).is_none()) {
            // The caret can be a moment behind the keyboard.
            let began = Instant::now();
            while !self.write(text) {
                if began.elapsed() > Duration::from_secs(2) {
                    return Err("no text field takes this text".into());
                }
                sleep(Duration::from_millis(100)).await;
            }
            return Ok(());
        }
        for c in text.chars() {
            let (usage, shift) = ictl_device::hid::ascii_to_usage(c).expect("checked");
            self.hid().await?.press(KEYBOARD_PAGE, usage, if shift { &[SHIFT] } else { &[] }, 0.01).await?;
            sleep(Duration::from_millis(15)).await;
        }
        Ok(())
    }

    /// What no key types is put in the field as a screen reader would: an iOS 27 Simulator's pasteboard takes
    /// nothing from the Mac.
    fn write(&mut self, text: &str) -> bool {
        autoreleasepool(|_| {
            let (front, token) = self.front()?;
            unsafe {
                let _: () = msg_send![&*front, setBridgeDelegateToken: &*token];
                let root: Option<Retained<AnyObject>> = msg_send![&*self.translator, macPlatformElementFromTranslation: &*front];
                let root = root?;
                let mut all = Vec::new();
                fields(&root, 0, &token, &mut all);
                // Before iOS 26 no field says it has the caret: then there must be no choice.
                let only = all.len() == 1;
                let (field, has, _) = all.into_iter().find(|f| f.2 || only)?;
                let _: () = msg_send![&*field, setAccessibilityValue: &*NSString::from_str(&(has + text))];
            }
            Some(())
        })
        .is_some()
    }

    pub async fn key(&mut self, usage: u64, modifiers: &[u64]) -> Result<()> {
        self.hid().await?.press(KEYBOARD_PAGE, usage, modifiers, 0.03).await
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        let usage = match button {
            Button::Home => MENU,
            Button::Lock => POWER,
            Button::VolumeUp => 0xE9,
            Button::VolumeDown => 0xEA,
        };
        self.hid().await?.press(CONSUMER_PAGE, usage, &[], 0.1).await
    }

    // MARK: Apps

    fn start(&mut self, bundle: &str, arguments: &[String]) -> Result<u64> {
        let pid = autoreleasepool(|_| unsafe {
            let options: Retained<NSMutableDictionary<NSString, AnyObject>> = NSMutableDictionary::new();
            let words: Vec<_> = arguments.iter().map(|a| NSString::from_str(a)).collect();
            let words = NSArray::from_retained_slice(&words);
            let _: () = msg_send![&*options, setObject: &*words, forKey: &*NSString::from_str("arguments")];
            let mut pid: c_int = 0;
            let mut error: *mut NSError = std::ptr::null_mut();
            let ok: Bool = msg_send![&*self.device, launchApplicationWithID: &*NSString::from_str(bundle), options: &*options, pid: &mut pid, error: &mut error];
            if ok.as_bool() { Ok(pid) } else { Err(format!("could not launch {bundle} (is it installed?): {}", said(error))) }
        })?;
        self.bundles.insert(pid, bundle.to_owned());
        Ok(pid as u64)
    }

    pub async fn launch(&mut self, bundle: &str, arguments: &[String]) -> Result<u64> {
        if let Some(log) = self.log.clone() {
            // Only simctl puts what an app prints in a file.
            let (udid, log) = (self.udid.clone(), log.to_string_lossy().into_owned());
            let (out, err) = (format!("--stdout={log}"), format!("--stderr={log}"));
            let mut args = vec!["launch", "--terminate-running-process", &out, &err, &udid, bundle];
            args.extend(arguments.iter().map(String::as_str));
            let said = String::from_utf8_lossy(&self.simctl(&args).await?).into_owned();
            let pid = said.trim().rsplit(' ').next().and_then(|p| p.parse::<i32>().ok()).ok_or(format!("could not launch {bundle}"))?;
            self.bundles.insert(pid, bundle.to_owned());
            return Ok(pid as u64);
        }
        self.terminate(bundle).await?;
        self.start(bundle, arguments)
    }

    pub async fn activate(&mut self, bundle: &str, url: Option<&str>) -> Result<u64> {
        if let Some(url) = url {
            self.open_url(url)?;
        }
        self.start(bundle, &[])
    }

    fn open_url(&self, url: &str) -> Result<()> {
        autoreleasepool(|_| unsafe {
            let address = NSURL::URLWithString(&NSString::from_str(url)).ok_or(format!("'{url}' is not a link"))?;
            let mut error: *mut NSError = std::ptr::null_mut();
            let ok: Bool = msg_send![&*self.device, openURL: &*address, error: &mut error];
            if ok.as_bool() { Ok(()) } else { Err(format!("the Simulator could not open {url}: {}", said(error))) }
        })
    }

    pub async fn terminate(&mut self, bundle: &str) -> Result<()> {
        // It answers no when the app is not running.
        autoreleasepool(|_| unsafe {
            let _: Bool = msg_send![&*self.device, terminateApplicationWithID: &*NSString::from_str(bundle), error: std::ptr::null_mut::<*mut NSError>()];
        });
        Ok(())
    }

    /// The app that came to the front when the link was opened.
    pub async fn app_for_url(&mut self, url: &str) -> Result<String> {
        let before = self.frontmost().await?;
        self.open_url(url)?;
        let began = Instant::now();
        loop {
            sleep(Duration::from_millis(200)).await;
            let now = self.frontmost().await?;
            if now > 0 && (now != before || began.elapsed() > Duration::from_secs(3)) {
                return Ok(self.bundle_of(now as i32));
            }
        }
    }

    pub async fn start_log(&mut self, to: Option<PathBuf>) -> Result<()> {
        if let Some(path) = &to {
            std::fs::write(path, "").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        self.log = to;
        Ok(())
    }

    pub async fn end_log(&mut self, _app: &str) -> Result<()> {
        self.log = None;
        Ok(())
    }
}

pub async fn install(udid: &str, package: &Path) -> Result<()> {
    let out = tokio::process::Command::new("/usr/bin/xcrun").args(["simctl", "install", udid]).arg(package).output().await;
    let out = out.map_err(|e| format!("simctl could not run: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(role: &str, label: &str, parent: Option<usize>) -> Seen {
        let frame = Frame { x: 0.0, y: 0.0, w: 402.0, h: 874.0 };
        Seen { role: role.into(), label: label.into(), enabled: true, frame, parent, ..Default::default() }
    }

    #[test]
    fn only_booted_iphones_and_ipads_are_listed() {
        let list = json!({"devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-27-1": [
                {"udid": "A", "name": "iPhone 17", "state": "Booted"}, {"udid": "B", "name": "iPhone 16", "state": "Shutdown"}],
            "com.apple.CoreSimulator.SimRuntime.watchOS-13-0": [{"udid": "C", "name": "Watch", "state": "Booted"}]}});
        assert_eq!(booted(&list), vec![("A".into(), "iPhone 17".into(), "27.1".into())]);
    }

    #[test]
    fn an_element_is_named_as_a_flow_names_it() {
        let mut field = one("AXTextField", "", Some(0));
        (field.subrole, field.value, field.placeholder) = ("AXSearchField".into(), "Search".into(), "Search".into());
        let s = screen(&[one("AXApplication", "App", None), field, one("AXHeading", "Title", Some(0))], 7, false);
        assert_eq!((s.nodes[1].kind, s.nodes[1].value.as_str()), ("SearchField", ""));
        assert_eq!((s.nodes[2].kind, s.pid, s.alert().is_none()), ("StaticText", 7, true));
    }

    #[test]
    fn what_springboard_asks_is_an_alert() {
        let tree = [one("AXApplication", " ", None), one("AXSheet", "Allow?", Some(0)), one("AXStaticText", "Allow?", Some(1)), one("AXButton", "Allow", Some(1))];
        let s = screen(&tree, 1, true);
        assert_eq!(s.alert().map(|(title, b)| (title, s.nodes[b[0]].label.clone())), Some(("Allow?".into(), "Allow".into())));
    }

    #[test]
    fn a_touch_at_the_rim_is_a_system_gesture() {
        assert_eq!((Edge::at((0.5, 0.5)), Edge::at((0.5, 0.99)), Edge::at((0.0, 0.5))), (Edge::None, Edge::Bottom, Edge::Left));
    }
}
