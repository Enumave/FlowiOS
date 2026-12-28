//! Native `AVPlayer` for iOS, drawn BEHIND the web view.
//!
//! Why: a `<video>` in a web view cannot ask iOS to float it when the app is left. An
//! `AVPictureInPictureController` on an `AVPlayerLayer` can
//! (`canStartPictureInPictureAutomaticallyFromInline`), which is what gives the swipe-up-to-leave Picture in
//! Picture that YouTube's own app has. It is used directly, not through `AVPlayerViewController`, because it says
//! whether the window can start and why it did not, and it can also be started from the page's button.
//!
//! The native picture sits under the web view and the web view is made see-through, so Flow's own
//! controls, gestures and subtitles stay on top, in the page, as before. The page tells this side where
//! the player is (`native_player_set_frame`). The in-app mini player floats over other pages, so there the
//! picture goes in front of the web view, with openings for the page's buttons. Only compiled for iOS, and only from src-tauri/src/ (see
//! ios-immersive.py).

use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use block2::Block;
use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyObject, AnyProtocol, Bool, ClassBuilder, Sel};
use objc2::{class, msg_send, sel};
use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use crate::ios_chrome::{on_main_thread, root_view_controller, set_playback_audio_session};

// `AVPictureInPictureController` lives in AVKit; the web view is WebKit's.
#[link(name = "AVKit", kind = "framework")]
#[link(name = "AVFoundation", kind = "framework")]
#[link(name = "QuartzCore", kind = "framework")]
#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

/// The player, the view that holds its picture, the picture itself (an `AVPlayerLayer`, owned by the view) and
/// what floats it, while one is open, or null. Main thread only.
static PLAYER: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static VIEW: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static LAYER: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static PIP: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Whether the view is in front of the web view (the mini player) rather than behind it.
static ON_TOP: AtomicBool = AtomicBool::new(false);
/// Where the floating window is between its states, and whether the page's button asked for it.
static PIP_STARTING: AtomicBool = AtomicBool::new(false);
static PIP_STOPPING: AtomicBool = AtomicBool::new(false);
static PIP_BY_BUTTON: AtomicBool = AtomicBool::new(false);
/// Whether to carry on playing once the floating window is gone.
static PLAY_AFTER_PIP: AtomicBool = AtomicBool::new(false);
/// Whether the video was playing when the app began to be left, and whether the app then really left.
static WAS_PLAYING: AtomicBool = AtomicBool::new(false);
static LEFT: AtomicBool = AtomicBool::new(false);
/// The picture's layer has let go of the player, so that the sound carries on in the background.
static DETACHED: AtomicBool = AtomicBool::new(false);
/// What happened to the floating window since the page last asked.
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
const MAX_NOTES: usize = 40;
/// The app's web view while the player is open (it lives as long as the app; not owned here), and what
/// it and its parents looked like before they were made see-through, to put back on close.
static WEB_VIEW: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static SAVED_WEB_OPAQUE: AtomicBool = AtomicBool::new(true);
static SAVED_WEB_BACKGROUND: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static SAVED_SCROLL_BACKGROUND: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static SAVED_ROOT_BACKGROUND: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static SAVED_UNDER_PAGE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// The speed to play at (an `f32`'s bits). AVPlayer starts playing as soon as its rate is set above zero,
/// so the speed is kept here and applied when playback starts or, if it is playing, at once.
static DESIRED_RATE: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0

/// Counts opens and closes, so that an open that was slow to build its item can see it was cancelled meanwhile.
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn desired_rate() -> f32 {
    f32::from_bits(DESIRED_RATE.load(Ordering::Acquire))
}

/// How the player starts: playing or paused, how fast, how loud.
#[derive(Clone, Deserialize)]
pub struct Settings {
    autoplay: bool,
    rate: f64,
    volume: f64,
    muted: bool,
}

/// How the player is doing, for the page's stand-in for the `<video>` element to report.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerState {
    time: f64,
    duration: f64,
    rate: f64,
    playing: bool,
    waiting: bool,
    ready: bool,
    failed: bool,
    error: String,
    ended: bool,
    width: f64,
    height: f64,
    buffered_end: f64,
    pip_possible: bool,
    /// Floating over the app, because the page's button asked for it.
    floating: bool,
    notes: Vec<String>,
}

/// A box in page pixels (which are points).
#[derive(Clone, Deserialize)]
pub struct Cutout {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Where the player is on the page, in page pixels, from the page's top left.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius: f64,
    /// In front of the web view rather than behind it.
    on_top: bool,
    /// Round openings in a picture that is in front, from its top left, where the page shows through.
    cutouts: Vec<Cutout>,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}
// SAFETY: matches the layout and encoding of CoreGraphics' `CGPoint`.
unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}
// SAFETY: matches the layout and encoding of CoreGraphics' `CGSize`.
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}
// SAFETY: matches the layout and encoding of CoreGraphics' `CGRect`.
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

/// CoreGraphics' `CGPath`, only ever handled by pointer.
#[repr(C)]
struct CGPath {
    _private: [u8; 0],
}
// SAFETY: matches the encoding of CoreGraphics' `CGPathRef`.
unsafe impl RefEncode for CGPath {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGPath", &[]));
}

/// CoreMedia's `CMTime`: `value / timescale` seconds, valid while `flags` has bit 0 set.
#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}
// SAFETY: matches the layout and encoding of CoreMedia's `CMTime`.
unsafe impl Encode for CMTime {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[i64::ENCODING, i32::ENCODING, u32::ENCODING, i64::ENCODING],
    );
}

/// CoreMedia's `CMTimeRange`: a start and a duration.
#[repr(C)]
#[derive(Clone, Copy)]
struct CMTimeRange {
    start: CMTime,
    duration: CMTime,
}
// SAFETY: matches the layout and encoding of CoreMedia's `CMTimeRange`.
unsafe impl Encode for CMTimeRange {
    const ENCODING: Encoding = Encoding::Struct("?", &[CMTime::ENCODING, CMTime::ENCODING]);
}

const CM_TIME_VALID: u32 = 1;
/// Positive infinity, negative infinity and indefinite (a live stream's duration): not a number of seconds.
const CM_TIME_NOT_FINITE: u32 = (1 << 2) | (1 << 3) | (1 << 4);

fn cm_time(seconds: f64) -> CMTime {
    CMTime {
        value: (seconds.max(0.0) * 1000.0) as i64,
        timescale: 1000,
        flags: CM_TIME_VALID,
        epoch: 0,
    }
}

fn cm_seconds(time: CMTime) -> f64 {
    if time.flags & CM_TIME_VALID == 0 || time.flags & CM_TIME_NOT_FINITE != 0 || time.timescale <= 0 {
        return 0.0;
    }
    time.value as f64 / f64::from(time.timescale)
}

/// An `NSString` as a Rust string, or empty for nil.
///
/// SAFETY: `string` must be nil or a live `NSString`.
unsafe fn rust_string(string: *mut AnyObject) -> String {
    if string.is_null() {
        return String::new();
    }
    // SAFETY: per the contract; `UTF8String` is valid until the next autorelease pool drain and is
    // copied out at once.
    unsafe {
        let chars: *const c_char = msg_send![string, UTF8String];
        if chars.is_null() {
            return String::new();
        }
        CStr::from_ptr(chars).to_string_lossy().into_owned()
    }
}

/// Keeps a reference to `object` in `slot` (null for nil), to put back later.
///
/// SAFETY: `object` must be nil or a live object.
unsafe fn keep(slot: &AtomicPtr<AnyObject>, object: *mut AnyObject) {
    // SAFETY: per the contract.
    let kept = unsafe { Retained::retain(object) }.map_or(std::ptr::null_mut(), Retained::into_raw);
    slot.store(kept, Ordering::Release);
}

/// Takes the reference out of `slot` and gives it back to the caller to use, then let go of.
fn take(slot: &AtomicPtr<AnyObject>) -> Option<Retained<AnyObject>> {
    let object = slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
    // SAFETY: only `keep` fills the slot, with a reference it made.
    unsafe { Retained::from_raw(object) }
}

/// The web view among `view` and the views under it, or null.
///
/// SAFETY: `view` must be nil or a live view. Main thread.
unsafe fn find_web_view(view: *mut AnyObject, depth: u32) -> *mut AnyObject {
    if view.is_null() || depth > 4 {
        return std::ptr::null_mut();
    }
    // SAFETY: per the contract.
    unsafe {
        let is_web_view: Bool = msg_send![view, isKindOfClass: class!(WKWebView)];
        if is_web_view.as_bool() {
            return view;
        }
        let children: *mut AnyObject = msg_send![view, subviews];
        let count: usize = msg_send![children, count];
        for index in 0..count {
            let child: *mut AnyObject = msg_send![children, objectAtIndex: index];
            let found = find_web_view(child, depth + 1);
            if !found.is_null() {
                return found;
            }
        }
    }
    std::ptr::null_mut()
}

/// Cuts `cutouts` out of `view`, so that the page's own buttons show there, or takes that away if there are none.
///
/// SAFETY: `view` must be live. Main thread.
unsafe fn cut_out(view_layer: *mut AnyObject, bounds: CGRect, cutouts: &[Cutout]) {
    // SAFETY: per the contract.
    unsafe {
        if cutouts.is_empty() {
            let _: () = msg_send![view_layer, setMask: std::ptr::null_mut::<AnyObject>()];
            return;
        }
        let path: *mut AnyObject = msg_send![class!(UIBezierPath), bezierPathWithRect: bounds];
        for cutout in cutouts {
            let rect = CGRect {
                origin: CGPoint { x: cutout.x, y: cutout.y },
                size: CGSize { width: cutout.width, height: cutout.height },
            };
            let circle: *mut AnyObject = msg_send![class!(UIBezierPath), bezierPathWithOvalInRect: rect];
            let _: () = msg_send![path, appendPath: circle];
        }
        let outline: *const CGPath = msg_send![path, CGPath];
        // The constant's value is this name.
        let even_odd: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c"even-odd".as_ptr()];
        let mask: *mut AnyObject = msg_send![class!(CAShapeLayer), layer];
        let _: () = msg_send![mask, setFrame: bounds];
        let _: () = msg_send![mask, setFillRule: even_odd];
        let _: () = msg_send![mask, setPath: outline];
        let _: () = msg_send![view_layer, setMask: mask];
    }
}

/// Puts the player's view and its picture where the page says the player is.
///
/// SAFETY: all three must be live. Main thread.
unsafe fn apply_frame(view: *mut AnyObject, picture: *mut AnyObject, web_view: *mut AnyObject, frame: &Frame) {
    // SAFETY: per the contract.
    unsafe {
        let web_frame: CGRect = msg_send![web_view, frame];
        let rect = CGRect {
            origin: CGPoint {
                x: web_frame.origin.x + frame.x,
                y: web_frame.origin.y + frame.y,
            },
            size: CGSize {
                width: frame.width.max(0.0),
                height: frame.height.max(0.0),
            },
        };
        let bounds = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: rect.size,
        };
        // Layers glide to a new place by default, which would trail behind the page.
        let _: () = msg_send![class!(CATransaction), begin];
        let _: () = msg_send![class!(CATransaction), setDisableActions: Bool::YES];
        let _: () = msg_send![view, setFrame: rect];
        let _: () = msg_send![picture, setFrame: bounds];
        let layer: *mut AnyObject = msg_send![view, layer];
        let _: () = msg_send![layer, setCornerRadius: frame.radius.max(0.0)];
        cut_out(layer, bounds, &frame.cutouts);
        let _: () = msg_send![class!(CATransaction), commit];
        if ON_TOP.swap(frame.on_top, Ordering::AcqRel) != frame.on_top {
            let parent: *mut AnyObject = msg_send![web_view, superview];
            if frame.on_top {
                let _: () = msg_send![parent, insertSubview: view, aboveSubview: web_view];
            } else {
                let _: () = msg_send![parent, insertSubview: view, belowSubview: web_view];
            }
        }
    }
}

/// Makes the web view see-through so the player behind it shows where the page leaves a hole, and
/// paints what is behind the page in `backdrop`.
///
/// SAFETY: both views must be live. Main thread.
unsafe fn make_see_through(web_view: *mut AnyObject, root_view: *mut AnyObject, backdrop: [f64; 3]) {
    // SAFETY: per the contract.
    unsafe {
        let opaque: Bool = msg_send![web_view, isOpaque];
        SAVED_WEB_OPAQUE.store(opaque.as_bool(), Ordering::Release);
        let web_background: *mut AnyObject = msg_send![web_view, backgroundColor];
        keep(&SAVED_WEB_BACKGROUND, web_background);
        let scroll_view: *mut AnyObject = msg_send![web_view, scrollView];
        let scroll_background: *mut AnyObject = msg_send![scroll_view, backgroundColor];
        keep(&SAVED_SCROLL_BACKGROUND, scroll_background);
        let root_background: *mut AnyObject = msg_send![root_view, backgroundColor];
        keep(&SAVED_ROOT_BACKGROUND, root_background);

        let clear: *mut AnyObject = msg_send![class!(UIColor), clearColor];
        // iOS 15+: the colour WebKit paints under the page. Left alone it can fill a "transparent" page with
        // a solid colour, which hides the player behind it.
        let has_under_page: Bool = msg_send![web_view, respondsToSelector: sel!(setUnderPageBackgroundColor:)];
        if has_under_page.as_bool() {
            let under_page: *mut AnyObject = msg_send![web_view, underPageBackgroundColor];
            keep(&SAVED_UNDER_PAGE, under_page);
            let _: () = msg_send![web_view, setUnderPageBackgroundColor: clear];
        }
        let _: () = msg_send![web_view, setOpaque: Bool::NO];
        let _: () = msg_send![web_view, setBackgroundColor: clear];
        let _: () = msg_send![scroll_view, setOpaque: Bool::NO];
        let _: () = msg_send![scroll_view, setBackgroundColor: clear];
        let color: *mut AnyObject = msg_send![
            class!(UIColor),
            colorWithRed: backdrop[0],
            green: backdrop[1],
            blue: backdrop[2],
            alpha: 1.0_f64
        ];
        let _: () = msg_send![root_view, setBackgroundColor: color];
    }
}

/// Puts back what `make_see_through` changed.
///
/// SAFETY: both views must be live. Main thread.
unsafe fn make_opaque_again(web_view: *mut AnyObject, root_view: *mut AnyObject) {
    let web_background = take(&SAVED_WEB_BACKGROUND);
    let scroll_background = take(&SAVED_SCROLL_BACKGROUND);
    let root_background = take(&SAVED_ROOT_BACKGROUND);
    let under_page = take(&SAVED_UNDER_PAGE);
    let ptr = |kept: &Option<Retained<AnyObject>>| {
        kept.as_ref().map_or(std::ptr::null_mut(), |object| Retained::as_ptr(object).cast_mut())
    };
    // SAFETY: per the contract; the colours are kept alive by the references above.
    unsafe {
        let scroll_view: *mut AnyObject = msg_send![web_view, scrollView];
        let _: () = msg_send![web_view, setOpaque: Bool::new(SAVED_WEB_OPAQUE.load(Ordering::Acquire))];
        let _: () = msg_send![web_view, setBackgroundColor: ptr(&web_background)];
        let _: () = msg_send![scroll_view, setBackgroundColor: ptr(&scroll_background)];
        let _: () = msg_send![root_view, setBackgroundColor: ptr(&root_background)];
        let has_under_page: Bool = msg_send![web_view, respondsToSelector: sel!(setUnderPageBackgroundColor:)];
        if has_under_page.as_bool() {
            let _: () = msg_send![web_view, setUnderPageBackgroundColor: ptr(&under_page)];
        }
    }
}

/// Adds a line for the page's log. Kept until the page asks for the player's state, because the ones that
/// matter come while the app is being left, when the page may not be running.
fn note(line: impl Into<String>) {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    let at = STARTED.get_or_init(Instant::now).elapsed().as_secs_f64();
    let mut notes = NOTES.lock().unwrap_or_else(PoisonError::into_inner);
    if notes.len() >= MAX_NOTES {
        notes.remove(0);
    }
    notes.push(format!("[{at:.2}] {}", line.into()));
}

/// An `NSError` as its domain, code and description.
///
/// SAFETY: `error` must be nil or a live `NSError`.
unsafe fn describe_error(error: *mut AnyObject) -> String {
    if error.is_null() {
        return "no reason given".to_string();
    }
    // SAFETY: per the contract.
    unsafe {
        let domain: *mut AnyObject = msg_send![error, domain];
        let code: isize = msg_send![error, code];
        let description: *mut AnyObject = msg_send![error, localizedDescription];
        format!("{} {code}: {}", rust_string(domain), rust_string(description))
    }
}

/// Whether the video is in the floating window. Main thread.
fn pip_active() -> bool {
    let pip = PIP.load(Ordering::Acquire);
    if pip.is_null() {
        return false;
    }
    // SAFETY: live while stored; main thread.
    let active: Bool = unsafe { msg_send![pip, isPictureInPictureActive] };
    active.as_bool()
}

/// Whether iOS would start the floating window now. Main thread.
fn pip_possible() -> bool {
    let pip = PIP.load(Ordering::Acquire);
    if pip.is_null() {
        return false;
    }
    // SAFETY: live while stored; main thread.
    let possible: Bool = unsafe { msg_send![pip, isPictureInPicturePossible] };
    possible.as_bool()
}

/// The player's rate, 0 when paused or gone. Main thread.
fn player_rate() -> f32 {
    let player = PLAYER.load(Ordering::Acquire);
    if player.is_null() {
        return 0.0;
    }
    // SAFETY: live while stored; main thread.
    unsafe { msg_send![player, rate] }
}

fn stop_pip() {
    let pip = PIP.load(Ordering::Acquire);
    if pip.is_null() || !pip_active() || PIP_STOPPING.swap(true, Ordering::AcqRel) {
        return;
    }
    PLAY_AFTER_PIP.store(player_rate() != 0.0, Ordering::Release);
    // SAFETY: live while stored; main thread.
    unsafe {
        let _: () = msg_send![pip, stopPictureInPicture];
    }
}

extern "C-unwind" fn pip_will_start(_delegate: &AnyObject, _selector: Sel, _pip: *mut AnyObject) {
    // A window that opens late needs the picture back.
    reattach_picture();
    PIP_STARTING.store(true, Ordering::Release);
    note("will start");
}

extern "C-unwind" fn pip_did_start(_delegate: &AnyObject, _selector: Sel, _pip: *mut AnyObject) {
    PIP_STARTING.store(false, Ordering::Release);
    note("DID START");
}

extern "C-unwind" fn pip_failed_to_start(
    _delegate: &AnyObject,
    _selector: Sel,
    _pip: *mut AnyObject,
    error: *mut AnyObject,
) {
    PIP_STARTING.store(false, Ordering::Release);
    PIP_BY_BUTTON.store(false, Ordering::Release);
    if LEFT.load(Ordering::Acquire) && WAS_PLAYING.load(Ordering::Acquire) {
        play_in_background();
    }
    // SAFETY: AVKit passes a live error, on the main thread.
    note(format!("FAILED to start: {}", unsafe { describe_error(error) }));
}

extern "C-unwind" fn pip_will_stop(_delegate: &AnyObject, _selector: Sel, _pip: *mut AnyObject) {
    PIP_STOPPING.store(true, Ordering::Release);
}

extern "C-unwind" fn pip_did_stop(_delegate: &AnyObject, _selector: Sel, _pip: *mut AnyObject) {
    PIP_STOPPING.store(false, Ordering::Release);
    PIP_BY_BUTTON.store(false, Ordering::Release);
    note(format!("did stop, rate={:.1}", player_rate()));
    // Coming back into the app is not a pause.
    if PLAY_AFTER_PIP.swap(false, Ordering::AcqRel) && player_rate() == 0.0 {
        play_on_main();
    }
}

/// The floating window's own "back to the app" button. The page still has the player where it was, so there is
/// nothing to rebuild and iOS can fly the picture back into place at once.
extern "C-unwind" fn pip_restore(
    _delegate: &AnyObject,
    _selector: Sel,
    _pip: *mut AnyObject,
    done: *mut Block<dyn Fn(Bool)>,
) {
    PIP_STOPPING.store(true, Ordering::Release);
    PLAY_AFTER_PIP.store(player_rate() != 0.0, Ordering::Release);
    // SAFETY: AVKit passes a live block, or nil.
    if let Some(done) = unsafe { done.as_ref() } {
        done.call((Bool::YES,));
    }
}

/// The one object told what the floating window does, made on first use and never released (the controller
/// only holds it weakly), or null if it could not be made. Main thread.
fn pip_delegate() -> *mut AnyObject {
    static DELEGATE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
    let existing = DELEGATE.load(Ordering::Acquire);
    if !existing.is_null() {
        return existing;
    }
    let Some(mut builder) = ClassBuilder::new(c"FlowPictureInPictureDelegate", class!(NSObject)) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the methods have the shapes AVPictureInPictureControllerDelegate gives them.
    unsafe {
        if let Some(protocol) = AnyProtocol::get(c"AVPictureInPictureControllerDelegate") {
            builder.add_protocol(protocol);
        }
        builder.add_method(
            sel!(pictureInPictureControllerWillStartPictureInPicture:),
            pip_will_start as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(pictureInPictureControllerDidStartPictureInPicture:),
            pip_did_start as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(pictureInPictureController:failedToStartPictureInPictureWithError:),
            pip_failed_to_start as extern "C-unwind" fn(_, _, _, _),
        );
        builder.add_method(
            sel!(pictureInPictureControllerWillStopPictureInPicture:),
            pip_will_stop as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(pictureInPictureControllerDidStopPictureInPicture:),
            pip_did_stop as extern "C-unwind" fn(_, _, _),
        );
        builder.add_method(
            sel!(pictureInPictureController:restoreUserInterfaceForPictureInPictureStopWithCompletionHandler:),
            pip_restore as extern "C-unwind" fn(_, _, _, _),
        );
        let class = builder.register();
        let allocated: Allocated<AnyObject> = msg_send![class, alloc];
        let created: Option<Retained<AnyObject>> = msg_send![allocated, init];
        let delegate = created.map_or(std::ptr::null_mut(), Retained::into_raw);
        DELEGATE.store(delegate, Ordering::Release);
        delegate
    }
}

/// The controller that floats `layer`'s video, by itself when the app is left, or null if the device cannot.
/// The caller owns the reference.
///
/// SAFETY: `layer` must be a live `AVPlayerLayer`. Main thread.
unsafe fn make_pip(layer: *mut AnyObject) -> *mut AnyObject {
    // SAFETY: per the contract.
    unsafe {
        let supported: Bool = msg_send![class!(AVPictureInPictureController), isPictureInPictureSupported];
        if !supported.as_bool() {
            note("this device says it has no Picture in Picture");
            return std::ptr::null_mut();
        }
        let allocated: Allocated<AnyObject> = msg_send![class!(AVPictureInPictureController), alloc];
        let created: Option<Retained<AnyObject>> = msg_send![allocated, initWithPlayerLayer: layer];
        let Some(pip) = created else {
            note("AVPictureInPictureController could not be created");
            return std::ptr::null_mut();
        };
        let pip = Retained::into_raw(pip);
        let _: () = msg_send![pip, setDelegate: pip_delegate()];
        // The point of all this: floats the video by itself when the app is swiped away.
        let _: () = msg_send![pip, setCanStartPictureInPictureAutomaticallyFromInline: Bool::YES];
        pip
    }
}

/// Makes the app's audio session one that may play on in the background, which Picture in Picture needs, and
/// starts it. Set again for each video, in case something else in the app has changed it since launch.
fn activate_audio_session() {
    set_playback_audio_session();
    // SAFETY: AVFoundation calls on the main thread; `error` is only written to by the call.
    unsafe {
        let session: *mut AnyObject = msg_send![class!(AVAudioSession), sharedInstance];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let done: Bool = msg_send![session, setActive: Bool::YES, error: &mut error];
        if !done.as_bool() {
            note(format!("the audio session did not start: {}", describe_error(error)));
        }
    }
}

/// The app is about to stop being the active one. iOS decides about the floating window right here, so this
/// writes down everything the decision can depend on.
pub(crate) fn app_will_resign_active() {
    let layer = LAYER.load(Ordering::Acquire);
    if layer.is_null() {
        return;
    }
    let playing = player_rate() != 0.0;
    WAS_PLAYING.store(playing, Ordering::Release);
    LEFT.store(false, Ordering::Release);
    // SAFETY: live while stored; main thread.
    unsafe {
        let pip = PIP.load(Ordering::Acquire);
        let auto: Bool = if pip.is_null() {
            Bool::NO
        } else {
            msg_send![pip, canStartPictureInPictureAutomaticallyFromInline]
        };
        let ready: Bool = msg_send![layer, isReadyForDisplay];
        let bounds: CGRect = msg_send![layer, bounds];
        let session: *mut AnyObject = msg_send![class!(AVAudioSession), sharedInstance];
        let category: *mut AnyObject = msg_send![session, category];
        note(format!(
            "leaving: possible={} auto={} active={} playing={playing} picture={} size={:.0}x{:.0} front={} audio={}",
            pip_possible(),
            auto.as_bool(),
            pip_active(),
            ready.as_bool(),
            bounds.size.width,
            bounds.size.height,
            ON_TOP.load(Ordering::Acquire),
            rust_string(category).trim_start_matches("AVAudioSessionCategory"),
        ));
    }
}

/// Keeps the sound going with no floating window (the screen was locked, or iOS would not float the video).
/// iOS pauses a video whose picture is still attached to a layer when the app is in the background, so the
/// layer lets go of the player and the player is told to go on.
fn play_in_background() {
    let layer = LAYER.load(Ordering::Acquire);
    if layer.is_null() || PLAYER.load(Ordering::Acquire).is_null() {
        return;
    }
    DETACHED.store(true, Ordering::Release);
    // SAFETY: live while stored; main thread.
    unsafe {
        let nothing: *mut AnyObject = std::ptr::null_mut();
        let _: () = msg_send![layer, setPlayer: nothing];
    }
    play_on_main();
    note("in the background with no floating window: the sound goes on");
}

/// Puts the picture back on its layer.
fn reattach_picture() {
    if !DETACHED.swap(false, Ordering::AcqRel) {
        return;
    }
    let layer = LAYER.load(Ordering::Acquire);
    let player = PLAYER.load(Ordering::Acquire);
    if layer.is_null() || player.is_null() {
        return;
    }
    // SAFETY: both are live while stored; main thread.
    unsafe {
        let _: () = msg_send![layer, setPlayer: player];
    }
}

/// The app really left. A video that was playing either floats (iOS has started that by now) or carries on as
/// sound alone.
pub(crate) fn app_did_enter_background() {
    let pip = PIP.load(Ordering::Acquire);
    if pip.is_null() {
        return;
    }
    LEFT.store(true, Ordering::Release);
    let starting = PIP_STARTING.load(Ordering::Acquire);
    let active = pip_active();
    note(format!("in background: active={active} starting={starting}"));
    if active || starting || !WAS_PLAYING.load(Ordering::Acquire) {
        return;
    }
    play_in_background();
}

/// The app is back. A video that floated because the app was left goes back into its place; one floated with the
/// page's button stays where it is.
pub(crate) fn app_did_become_active() {
    reattach_picture();
    if LEFT.swap(false, Ordering::AcqRel) && !PIP_BY_BUTTON.load(Ordering::Acquire) {
        stop_pip();
    }
}

/// Floats the video, or brings it back, for the page's button.
fn set_pip_on_main(on: bool) -> Result<(), String> {
    if !on {
        stop_pip();
        return Ok(());
    }
    let pip = PIP.load(Ordering::Acquire);
    if pip.is_null() || !pip_possible() {
        return Err("iOS does not allow it now".to_string());
    }
    PIP_BY_BUTTON.store(true, Ordering::Release);
    // SAFETY: live while stored; main thread.
    unsafe {
        let _: () = msg_send![pip, startPictureInPicture];
    }
    Ok(())
}

// ---- the lock screen and Control Center -----------------------------------------------------------
//
// The web player gets these from WebKit. A native player has to publish them itself: what is playing (title,
// channel, picture, progress) and what the buttons do. The buttons act here, natively, so they work while iOS
// has the page asleep; the page's player follows when it next looks (see nativeVideoFacade.ts).

// MediaPlayer is loaded and its key names looked up while the app runs. The app is linked by Xcode, which
// does not see a `#[link]` in this library, so naming the constants directly fails there ("undefined symbols").
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut std::ffi::c_void;
    fn dlsym(handle: *mut std::ffi::c_void, symbol: *const c_char) -> *mut std::ffi::c_void;
}
const RTLD_NOW: i32 = 2;

/// The loaded MediaPlayer framework, or null if it cannot be loaded.
fn media_player() -> *mut std::ffi::c_void {
    static HANDLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *HANDLE.get_or_init(|| {
        let path = c"/System/Library/Frameworks/MediaPlayer.framework/MediaPlayer";
        // SAFETY: a system framework by its fixed path.
        unsafe { dlopen(path.as_ptr(), RTLD_NOW) as usize }
    }) as *mut std::ffi::c_void
}

/// The value of one of MediaPlayer's `NSString *` constants, or nil if it is not there.
fn media_constant(name: &CStr) -> *mut AnyObject {
    let handle = media_player();
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `dlsym` gives the address of the constant, which holds the string; null if there is none.
    unsafe {
        let address = dlsym(handle, name.as_ptr()).cast::<*mut AnyObject>();
        if address.is_null() { std::ptr::null_mut() } else { *address }
    }
}

/// Seconds the skip buttons move.
const SKIP_SECONDS: f64 = 10.0;

/// Title and channel of what is playing, while there is something to show.
static NOW_PLAYING: Mutex<Option<(String, String)>> = Mutex::new(None);
/// The `MPMediaItemArtwork` for it (retained), once its picture has arrived.
static ARTWORK: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Counts what has been shown, so that a slow picture cannot land on the next video.
static SHOWN: AtomicU64 = AtomicU64::new(0);
/// The speed and length last published (bits of an `f32` and whole seconds), to publish again when they change.
static PUBLISHED_RATE: AtomicU32 = AtomicU32::new(0);
static PUBLISHED_DURATION: AtomicU64 = AtomicU64::new(0);
static COMMANDS_ADDED: AtomicBool = AtomicBool::new(false);

/// An `NSString`, autoreleased, or nil for text with a stray zero byte.
///
/// SAFETY: call on a thread with an autorelease pool (the main thread).
unsafe fn ns_string(text: &str) -> *mut AnyObject {
    let Ok(c_text) = CString::new(text) else {
        return std::ptr::null_mut();
    };
    // SAFETY: a zero-terminated UTF-8 string that outlives the call.
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c_text.as_ptr()] }
}

/// Where the player is (seconds), how long the video is (0 if not known) and how fast it is going.
fn clock() -> Option<(f64, f64, f32)> {
    let player = PLAYER.load(Ordering::Acquire);
    if player.is_null() {
        return None;
    }
    // SAFETY: live while stored; main thread.
    unsafe {
        let time: CMTime = msg_send![player, currentTime];
        let rate: f32 = msg_send![player, rate];
        let item: *mut AnyObject = msg_send![player, currentItem];
        let mut duration = 0.0;
        if !item.is_null() {
            let length: CMTime = msg_send![item, duration];
            duration = cm_seconds(length);
        }
        Some((cm_seconds(time), duration, rate))
    }
}

/// Writes what is playing to the lock screen. `at` overrides the position, for a seek still under way.
fn publish_now_playing(at: Option<f64>) {
    let Some((time, duration, rate)) = clock() else {
        return;
    };
    let Some((title, artist)) = NOW_PLAYING.lock().ok().and_then(|shown| shown.clone()) else {
        return;
    };
    PUBLISHED_RATE.store(rate.to_bits(), Ordering::Release);
    PUBLISHED_DURATION.store(duration as u64, Ordering::Release);
    // SAFETY: main thread; the dictionary keeps what is put in it, and the centre copies the dictionary.
    unsafe {
        let info: *mut AnyObject = msg_send![class!(NSMutableDictionary), dictionary];
        let set = |name: &CStr, value: *mut AnyObject| {
            let key = media_constant(name);
            if !key.is_null() && !value.is_null() {
                let _: () = msg_send![info, setObject: value, forKey: key];
            }
        };
        let number = |value: f64| -> *mut AnyObject { msg_send![class!(NSNumber), numberWithDouble: value] };
        set(c"MPMediaItemPropertyTitle", ns_string(&title));
        set(c"MPMediaItemPropertyArtist", ns_string(&artist));
        if duration > 0.0 {
            set(c"MPMediaItemPropertyPlaybackDuration", number(duration));
        }
        set(c"MPNowPlayingInfoPropertyElapsedPlaybackTime", number(at.unwrap_or(time)));
        set(c"MPNowPlayingInfoPropertyPlaybackRate", number(f64::from(rate)));
        set(c"MPMediaItemPropertyArtwork", ARTWORK.load(Ordering::Acquire));
        let centre: *mut AnyObject = msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
        let _: () = msg_send![centre, setNowPlayingInfo: info];
    }
}

/// The buttons the lock screen offers. Skip, not next and previous: those need the page to load another video.
fn remote_commands() -> [*mut AnyObject; 6] {
    // SAFETY: the shared command centre and its commands live as long as the app.
    unsafe {
        let centre: *mut AnyObject = msg_send![class!(MPRemoteCommandCenter), sharedCommandCenter];
        [
            msg_send![centre, playCommand],
            msg_send![centre, pauseCommand],
            msg_send![centre, togglePlayPauseCommand],
            msg_send![centre, skipForwardCommand],
            msg_send![centre, skipBackwardCommand],
            msg_send![centre, changePlaybackPositionCommand],
        ]
    }
}

/// Gives a command what it does. iOS keeps a copy of the block.
///
/// SAFETY: `command` must be an `MPRemoteCommand`.
unsafe fn on_command(command: *mut AnyObject, action: fn(*mut AnyObject)) {
    let handler = block2::RcBlock::new(move |event: *mut AnyObject| -> isize {
        action(event);
        0 // MPRemoteCommandHandlerStatusSuccess
    });
    // SAFETY: per the contract.
    unsafe {
        let _: *mut AnyObject = msg_send![command, addTargetWithHandler: &*handler];
    }
}

fn skip_by(seconds: f64) {
    if let Some((time, _, _)) = clock() {
        seek_on_main((time + seconds).max(0.0));
    }
}

fn add_remote_commands() {
    let [play, pause, toggle, forward, backward, position] = remote_commands();
    // SAFETY: each is the command it is named for; main thread.
    unsafe {
        let interval: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: SKIP_SECONDS];
        let intervals: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: interval];
        let _: () = msg_send![forward, setPreferredIntervals: intervals];
        let _: () = msg_send![backward, setPreferredIntervals: intervals];
        on_command(play, |_| play_on_main());
        on_command(pause, |_| pause_on_main());
        on_command(toggle, |_| {
            if clock().is_some_and(|(_, _, rate)| rate != 0.0) {
                pause_on_main();
            } else {
                play_on_main();
            }
        });
        on_command(forward, |_| skip_by(SKIP_SECONDS));
        on_command(backward, |_| skip_by(-SKIP_SECONDS));
        on_command(position, |event| {
            // This command's events are `MPChangePlaybackPositionCommandEvent`s (the outer SAFETY block covers it).
            let seconds: f64 = msg_send![event, positionTime];
            seek_on_main(seconds);
        });
    }
}

fn enable_remote_commands(on: bool) {
    for command in remote_commands() {
        // SAFETY: a live command; main thread.
        unsafe {
            let _: () = msg_send![command, setEnabled: Bool::new(on)];
        }
    }
}

/// Takes the video off the lock screen.
fn clear_now_playing() {
    SHOWN.fetch_add(1, Ordering::AcqRel);
    let shown = NOW_PLAYING.lock().ok().and_then(|mut shown| shown.take());
    drop(take(&ARTWORK));
    if shown.is_none() {
        return;
    }
    enable_remote_commands(false);
    // SAFETY: main thread.
    unsafe {
        let centre: *mut AnyObject = msg_send![class!(MPNowPlayingInfoCenter), defaultCenter];
        let nothing: *mut AnyObject = std::ptr::null_mut();
        let _: () = msg_send![centre, setNowPlayingInfo: nothing];
    }
}

/// Downloads the picture for the lock screen. Slow: not for the main thread.
fn load_image(url: &str) -> Option<ItemHandle> {
    autoreleasepool(|_| {
        // SAFETY: inside the pool; the image is made with `alloc` and handed on as a retained pointer.
        unsafe {
            let address: *mut AnyObject = msg_send![class!(NSURL), URLWithString: ns_string(url)];
            if address.is_null() {
                return None;
            }
            let data: *mut AnyObject = msg_send![class!(NSData), dataWithContentsOfURL: address];
            if data.is_null() {
                return None;
            }
            let allocated: Allocated<AnyObject> = msg_send![class!(UIImage), alloc];
            let image: Option<Retained<AnyObject>> = msg_send![allocated, initWithData: data];
            image.map(|image| ItemHandle(Retained::into_raw(image)))
        }
    })
}

/// Puts the picture on the lock screen, if the video it belongs to is still the one shown.
fn show_artwork(image: ItemHandle, number: u64) {
    // SAFETY: the retained pointer `load_image` made.
    let Some(image) = (unsafe { Retained::from_raw(image.get()) }) else {
        return;
    };
    if SHOWN.load(Ordering::Acquire) != number {
        return;
    }
    // SAFETY: main thread; the block owns the image for as long as iOS keeps the artwork.
    unsafe {
        let size: CGSize = msg_send![&*image, size];
        let picture = block2::RcBlock::new(move |_: CGSize| -> *mut AnyObject { Retained::as_ptr(&image).cast_mut() });
        let allocated: Allocated<AnyObject> = msg_send![class!(MPMediaItemArtwork), alloc];
        let artwork: Option<Retained<AnyObject>> =
            msg_send![allocated, initWithBoundsSize: size, requestHandler: &*picture];
        if let Some(artwork) = artwork {
            drop(take(&ARTWORK));
            ARTWORK.store(Retained::into_raw(artwork), Ordering::Release);
            publish_now_playing(None);
        }
    }
}

/// Takes down the player if there is one: out of the window, stopped, released, the web view opaque
/// again. Returns where it was, in seconds.
fn close_on_main() -> f64 {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    clear_now_playing();
    let player = PLAYER.swap(std::ptr::null_mut(), Ordering::AcqRel);
    let view = VIEW.swap(std::ptr::null_mut(), Ordering::AcqRel);
    let layer = LAYER.swap(std::ptr::null_mut(), Ordering::AcqRel);
    let pip = PIP.swap(std::ptr::null_mut(), Ordering::AcqRel);
    for flag in [&PIP_STARTING, &PIP_STOPPING, &PIP_BY_BUTTON, &PLAY_AFTER_PIP, &WAS_PLAYING, &LEFT, &ON_TOP, &DETACHED] {
        flag.store(false, Ordering::Release);
    }
    let web_view = WEB_VIEW.swap(std::ptr::null_mut(), Ordering::AcqRel);
    let mut seconds = 0.0;
    // SAFETY: the pointers are the ones `open_on_main` made from its own references, so taking those
    // references back and dropping them balances them. Everything here runs on the main thread.
    unsafe {
        if !player.is_null() {
            let time: CMTime = msg_send![player, currentTime];
            seconds = cm_seconds(time);
            let _: () = msg_send![player, pause];
        }
        let nothing: *mut AnyObject = std::ptr::null_mut();
        if !pip.is_null() {
            let _: () = msg_send![pip, setDelegate: nothing];
            let _: () = msg_send![pip, stopPictureInPicture];
            drop(Retained::from_raw(pip));
        }
        if !layer.is_null() {
            let _: () = msg_send![layer, setPlayer: nothing];
        }
        if !view.is_null() {
            let _: () = msg_send![view, removeFromSuperview];
            drop(Retained::from_raw(view));
        }
        if !web_view.is_null() {
            let root = root_view_controller();
            let root_view: *mut AnyObject = msg_send![root, view];
            make_opaque_again(web_view, root_view);
        }
        if !player.is_null() {
            drop(Retained::from_raw(player));
        }
    }
    seconds
}

/// A player item on its way from the thread that built it to the main thread, which then owns it.
struct ItemHandle(*mut AnyObject);
// SAFETY: it is a retained Objective-C object that nothing else touches until the main thread takes it.
unsafe impl Send for ItemHandle {}
impl ItemHandle {
    fn get(self) -> *mut AnyObject {
        self.0
    }
}

/// The HLS playlists the page made for a video (src/lib/nativeHls.ts).
#[derive(Deserialize)]
pub struct Playlists {
    master: String,
    video: String,
    audio: String,
}

/// What the playlist server hands out, newest last: path and text.
static PLAYLISTS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
static PLAYLIST_PORT: std::sync::Mutex<Option<u16>> = std::sync::Mutex::new(None);
static PLAYLIST_NUMBER: AtomicU64 = AtomicU64::new(0);

/// Answers one request for a playlist. AVPlayer reads playlists over HTTP only, so they need a server.
fn serve_playlist(mut stream: std::net::TcpStream) {
    use std::io::{Read, Write};
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") && request.len() < 8192 {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(count) => request.extend_from_slice(&chunk[..count]),
        }
    }
    let text = String::from_utf8_lossy(&request);
    let mut words = text.split_whitespace();
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let found = PLAYLISTS
        .lock()
        .ok()
        .and_then(|lists| lists.iter().find(|(name, _)| name == path).map(|(_, body)| body.clone()));
    let (status, body) = match found {
        Some(body) => ("200 OK", body),
        None => ("404 Not Found", String::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(body.as_bytes());
    }
}

/// The port of the playlist server on this device, started when first needed (and again if iOS closed it
/// while the app was asleep).
fn playlist_port() -> Result<u16, String> {
    let mut port = PLAYLIST_PORT.lock().map_err(|_| "the playlist server is stuck".to_string())?;
    if let Some(open) = *port {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], open));
        if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok() {
            return Ok(open);
        }
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let open = listener.local_addr().map_err(|error| error.to_string())?.port();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            // A dead socket only ever fails: stop, and the next open starts a new one.
            let Ok(stream) = connection else { break };
            std::thread::spawn(move || serve_playlist(stream));
        }
    });
    *port = Some(open);
    Ok(open)
}

/// Makes the playlists readable and returns the address of the one to open.
fn publish(playlists: Playlists) -> Result<String, String> {
    let port = playlist_port()?;
    let number = PLAYLIST_NUMBER.fetch_add(1, Ordering::AcqRel);
    let mut lists = PLAYLISTS.lock().map_err(|_| "the playlist server is stuck".to_string())?;
    lists.push((format!("/{number}/master.m3u8"), playlists.master));
    lists.push((format!("/{number}/video.m3u8"), playlists.video));
    lists.push((format!("/{number}/audio.m3u8"), playlists.audio));
    // The last few videos' worth is plenty.
    let extra = lists.len().saturating_sub(12);
    lists.drain(..extra);
    Ok(format!("http://127.0.0.1:{port}/{number}/master.m3u8"))
}

/// An `AVURLAsset` for `url`, autoreleased into the current pool.
///
/// SAFETY: call inside an autorelease pool.
unsafe fn url_asset(url: &str) -> Result<*mut AnyObject, String> {
    let c_url = CString::new(url).map_err(|_| "the address has a stray zero byte".to_string())?;
    // SAFETY: per the contract.
    unsafe {
        let text: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c_url.as_ptr()];
        let address: *mut AnyObject = msg_send![class!(NSURL), URLWithString: text];
        if address.is_null() {
            return Err("the address is not a valid URL".to_string());
        }
        let options: *mut AnyObject = std::ptr::null_mut();
        let asset: *mut AnyObject = msg_send![class!(AVURLAsset), URLAssetWithURL: address, options: options];
        if asset.is_null() {
            return Err("AVURLAsset could not be created".to_string());
        }
        Ok(asset)
    }
}

/// Adds the first track of `media` kind (`vide` or `soun`) of `source_asset` to `composition`.
///
/// This reads the file's header over the network and waits for it, so it must not run on the main thread.
///
/// SAFETY: call inside an autorelease pool; all three must be live.
unsafe fn add_track(composition: *mut AnyObject, source_asset: *mut AnyObject, media: &CStr, what: &str) -> Result<(), String> {
    // SAFETY: per the contract.
    unsafe {
        let kind: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: media.as_ptr()];
        let tracks: *mut AnyObject = msg_send![source_asset, tracksWithMediaType: kind];
        let source: *mut AnyObject = msg_send![tracks, firstObject];
        if source.is_null() {
            return Err(format!("the {what} file has no {what} track AVPlayer can read"));
        }
        let target: *mut AnyObject = msg_send![composition, addMutableTrackWithMediaType: kind, preferredTrackID: 0_i32];
        if target.is_null() {
            return Err(format!("no room for the {what} track"));
        }
        let range: CMTimeRange = msg_send![source, timeRange];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let inserted: Bool = msg_send![
            target,
            insertTimeRange: range,
            ofTrack: source,
            atTime: cm_time(0.0),
            error: &mut error as *mut *mut AnyObject
        ];
        if !inserted.as_bool() {
            let description: *mut AnyObject = if error.is_null() {
                std::ptr::null_mut()
            } else {
                msg_send![error, localizedDescription]
            };
            return Err(format!("the {what} track could not be used: {}", rust_string(description)));
        }
        Ok(())
    }
}

/// Starts reading an asset's tracks in the background, without waiting for them.
///
/// SAFETY: call inside an autorelease pool; `asset` must be live.
unsafe fn prime(asset: *mut AnyObject) {
    // SAFETY: per the contract.
    unsafe {
        let key: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c"tracks".as_ptr()];
        let keys: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: key];
        let handler = block2::RcBlock::new(|| {});
        let _: () = msg_send![asset, loadValuesAsynchronouslyForKeys: keys, completionHandler: &*handler];
    }
}

/// An `AVPlayerItem` for the video at `video_url`, with the sound of `audio_url` joined to it when there is one
/// (YouTube serves the best video and audio as separate files). Slow: it waits on the network.
fn build_item(video_url: &str, audio_url: Option<&str>) -> Result<ItemHandle, String> {
    autoreleasepool(|_| {
        // SAFETY: inside the pool; the one object kept past it is the item, which this makes with `alloc`
        // and hands on as a retained pointer.
        unsafe {
            let video_asset = url_asset(video_url)?;
            let item_asset = match audio_url {
                None => video_asset,
                Some(audio_url) => {
                    let audio_asset = url_asset(audio_url)?;
                    // Both files start loading now, side by side, instead of one after the other.
                    prime(video_asset);
                    prime(audio_asset);
                    let composition: *mut AnyObject = msg_send![class!(AVMutableComposition), composition];
                    add_track(composition, video_asset, c"vide", "video")?;
                    add_track(composition, audio_asset, c"soun", "audio")?;
                    composition
                }
            };
            let allocated: Allocated<AnyObject> = msg_send![class!(AVPlayerItem), alloc];
            let created: Option<Retained<AnyObject>> = msg_send![allocated, initWithAsset: item_asset];
            created
                .map(|item| ItemHandle(Retained::into_raw(item)))
                .ok_or_else(|| "AVPlayerItem could not be created".to_string())
        }
    })
}

/// Puts a player for `item` (which this takes over) behind the web view at `frame`, starting at `start`
/// seconds, and plays it.
fn open_on_main(item: *mut AnyObject, start: f64, frame: &Frame, backdrop: [f64; 3], settings: &Settings) -> Result<(), String> {
    close_on_main();
    // The player keeps the item once it has it; this reference is let go of when the function ends, on every path.
    // SAFETY: `item` is the retained pointer `build_item` made.
    let item_owner = unsafe { Retained::from_raw(item) };
    // SAFETY: UIKit/AVFoundation calls on the main thread. The player, the view and what floats it are each
    // kept alive by one reference turned into a raw pointer here and given back in `close_on_main`.
    unsafe {
        let root = root_view_controller();
        if root.is_null() {
            return Err("no window to show the player in".to_string());
        }
        let root_view: *mut AnyObject = msg_send![root, view];
        let web_view = find_web_view(root_view, 0);
        if web_view.is_null() {
            return Err("the web view was not found".to_string());
        }
        let parent: *mut AnyObject = msg_send![web_view, superview];
        if parent.is_null() {
            return Err("the web view is not in a window".to_string());
        }

        let allocated: Allocated<AnyObject> = msg_send![class!(AVPlayer), alloc];
        let item_ptr = item_owner.as_ref().map_or(std::ptr::null_mut(), |owner| Retained::as_ptr(owner).cast_mut());
        let created: Option<Retained<AnyObject>> = msg_send![allocated, initWithPlayerItem: item_ptr];
        let Some(player) = created else {
            return Err("AVPlayer could not be created".to_string());
        };
        let player = Retained::into_raw(player);
        // Start as soon as the first frames are there, instead of waiting for a large buffer first.
        let _: () = msg_send![player, setAutomaticallyWaitsToMinimizeStalling: Bool::NO];

        let allocated: Allocated<AnyObject> = msg_send![class!(UIView), alloc];
        let created: Option<Retained<AnyObject>> = msg_send![allocated, init];
        let Some(view) = created else {
            drop(Retained::from_raw(player));
            return Err("a view for the player could not be created".to_string());
        };
        let view = Retained::into_raw(view);
        // The view keeps the picture alive.
        let picture: *mut AnyObject = msg_send![class!(AVPlayerLayer), playerLayerWithPlayer: player];
        let view_layer: *mut AnyObject = msg_send![view, layer];
        let _: () = msg_send![view_layer, addSublayer: picture];
        // Flow's own controls are in the page: touches go to it even where the picture is in front.
        let _: () = msg_send![view, setUserInteractionEnabled: Bool::NO];
        // While iOS hands the video to the floating window the picture goes blank for a moment; black
        // there, instead of whatever lies behind, keeps that from showing as a flash.
        let black: *mut AnyObject = msg_send![class!(UIColor), blackColor];
        let _: () = msg_send![view, setBackgroundColor: black];
        let _: () = msg_send![view, setClipsToBounds: Bool::YES];

        make_see_through(web_view, root_view, backdrop);
        // Under the web view, so that the page stays on top; `apply_frame` moves it in front for the mini player.
        let _: () = msg_send![parent, insertSubview: view, belowSubview: web_view];
        apply_frame(view, picture, web_view, frame);

        // Both before playback starts, so that iOS sees a video that may float from its first frame.
        activate_audio_session();
        let pip = make_pip(picture);

        // Spectral keeps the voice's pitch at any speed, as the page's own video does.
        let spectral: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c"Spectral".as_ptr()];
        let _: () = msg_send![item_ptr, setAudioTimePitchAlgorithm: spectral];

        DESIRED_RATE.store((settings.rate.clamp(0.25, 4.0) as f32).to_bits(), Ordering::Release);
        let _: () = msg_send![player, setVolume: settings.volume.clamp(0.0, 1.0) as f32];
        let _: () = msg_send![player, setMuted: Bool::new(settings.muted)];
        if start > 1.0 {
            let _: () = msg_send![player, seekToTime: cm_time(start)];
        }
        if settings.autoplay {
            let _: () = msg_send![player, setRate: desired_rate()];
        }

        PLAYER.store(player, Ordering::Release);
        VIEW.store(view, Ordering::Release);
        LAYER.store(picture, Ordering::Release);
        PIP.store(pip, Ordering::Release);
        WEB_VIEW.store(web_view, Ordering::Release);
    }
    Ok(())
}

/// One line on how the player is doing, for the page to show: whether it is playing, where, and why not.
fn status_on_main() -> String {
    let player = PLAYER.load(Ordering::Acquire);
    if player.is_null() {
        return "closed".to_string();
    }
    // SAFETY: `player` is live while it is stored; main thread.
    unsafe {
        let rate: f32 = msg_send![player, rate];
        let control: isize = msg_send![player, timeControlStatus];
        let time: CMTime = msg_send![player, currentTime];
        let item: *mut AnyObject = msg_send![player, currentItem];
        let mut item_status: isize = 0;
        let mut error = String::new();
        if !item.is_null() {
            item_status = msg_send![item, status];
            let failure: *mut AnyObject = msg_send![item, error];
            if !failure.is_null() {
                let description: *mut AnyObject = msg_send![failure, localizedDescription];
                error = rust_string(description);
            }
        }
        let control = match control {
            0 => "paused",
            1 => "waiting",
            _ => "playing",
        };
        let item_status = match item_status {
            1 => "ready",
            2 => "FAILED",
            _ => "loading",
        };
        let mut line = format!("{item_status} {control} rate={rate:.1} t={:.1}s", cm_seconds(time));
        if !error.is_empty() {
            line.push_str(" err=");
            line.push_str(&error);
        }
        line
    }
}

/// The player's full state, or none when there is no player.
fn state_on_main() -> Option<PlayerState> {
    if let Some((_, duration, rate)) = clock() {
        if rate.to_bits() != PUBLISHED_RATE.load(Ordering::Acquire) || duration as u64 != PUBLISHED_DURATION.load(Ordering::Acquire) {
            publish_now_playing(None);
        }
    }
    let player = PLAYER.load(Ordering::Acquire);
    if player.is_null() {
        return None;
    }
    // SAFETY: `player` is live while it is stored; main thread.
    unsafe {
        let rate: f32 = msg_send![player, rate];
        let control: isize = msg_send![player, timeControlStatus];
        let time: CMTime = msg_send![player, currentTime];
        let time = cm_seconds(time);
        let item: *mut AnyObject = msg_send![player, currentItem];
        let mut state = PlayerState {
            time,
            duration: 0.0,
            rate: f64::from(rate),
            playing: control == 2,
            waiting: control == 1,
            ready: false,
            failed: false,
            error: String::new(),
            ended: false,
            width: 0.0,
            height: 0.0,
            buffered_end: 0.0,
            pip_possible: pip_possible(),
            floating: pip_active() && PIP_BY_BUTTON.load(Ordering::Acquire),
            notes: std::mem::take(&mut *NOTES.lock().unwrap_or_else(PoisonError::into_inner)),
        };
        if item.is_null() {
            return Some(state);
        }
        let item_status: isize = msg_send![item, status];
        state.ready = item_status == 1;
        state.failed = item_status == 2;
        if state.failed {
            let failure: *mut AnyObject = msg_send![item, error];
            if !failure.is_null() {
                let description: *mut AnyObject = msg_send![failure, localizedDescription];
                state.error = rust_string(description);
            }
        }
        let duration: CMTime = msg_send![item, duration];
        state.duration = cm_seconds(duration);
        let size: CGSize = msg_send![item, presentationSize];
        state.width = size.width;
        state.height = size.height;
        let ranges: *mut AnyObject = msg_send![item, loadedTimeRanges];
        let count: usize = msg_send![ranges, count];
        for index in 0..count {
            let value: *mut AnyObject = msg_send![ranges, objectAtIndex: index];
            let range: CMTimeRange = msg_send![value, CMTimeRangeValue];
            let start = cm_seconds(range.start);
            let end = start + cm_seconds(range.duration);
            if start <= time + 0.5 && time <= end && end > state.buffered_end {
                state.buffered_end = end;
            }
        }
        state.ended = state.duration > 0.0 && time >= state.duration - 0.15 && control == 0;
        Some(state)
    }
}

/// Plays at the wanted speed.
fn play_on_main() {
    let player = PLAYER.load(Ordering::Acquire);
    if !player.is_null() {
        // SAFETY: live while stored; main thread.
        unsafe {
            let _: () = msg_send![player, setRate: desired_rate()];
        }
    }
    publish_now_playing(None);
}

fn pause_on_main() {
    let player = PLAYER.load(Ordering::Acquire);
    if !player.is_null() {
        // SAFETY: live while stored; main thread.
        unsafe {
            let _: () = msg_send![player, pause];
        }
    }
    publish_now_playing(None);
}

/// Seeks to exactly `seconds` (skips and chapters must land where they say).
fn seek_on_main(seconds: f64) {
    let player = PLAYER.load(Ordering::Acquire);
    if !player.is_null() {
        let zero = cm_time(0.0);
        // SAFETY: live while stored; main thread.
        unsafe {
            let _: () = msg_send![player, seekToTime: cm_time(seconds), toleranceBefore: zero, toleranceAfter: zero];
        }
    }
    publish_now_playing(Some(seconds));
}

/// Sets the wanted speed, and applies it at once if the player is going.
fn set_rate_on_main(rate: f64) {
    DESIRED_RATE.store((rate.clamp(0.25, 4.0) as f32).to_bits(), Ordering::Release);
    let player = PLAYER.load(Ordering::Acquire);
    if !player.is_null() {
        // SAFETY: live while stored; main thread.
        unsafe {
            let current: f32 = msg_send![player, rate];
            if current != 0.0 {
                let _: () = msg_send![player, setRate: desired_rate()];
            }
        }
    }
    publish_now_playing(None);
}

fn set_volume_on_main(volume: f64, muted: bool) {
    let player = PLAYER.load(Ordering::Acquire);
    if !player.is_null() {
        // SAFETY: live while stored; main thread.
        unsafe {
            let _: () = msg_send![player, setVolume: volume.clamp(0.0, 1.0) as f32];
            let _: () = msg_send![player, setMuted: Bool::new(muted)];
        }
    }
}

/// Opens the native player behind the web view at `frame`, starting at `start` seconds, replacing any
/// that is open. `backdrop` is the page's own background colour, as red, green, blue from 0 to 1.
#[tauri::command]
pub async fn native_player_open(
    app: AppHandle,
    url: String,
    audio_url: Option<String>,
    playlists: Option<Playlists>,
    start: f64,
    frame: Frame,
    backdrop: [f64; 3],
    settings: Settings,
) -> Result<(), String> {
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    // Building the item waits on the network (the files' headers), so it is done off the main thread.
    let item = tauri::async_runtime::spawn_blocking(move || match playlists {
        // With playlists nothing is read here: AVPlayer fetches what it needs as it plays.
        Some(playlists) => build_item(&publish(playlists)?, None),
        None => build_item(&url, audio_url.as_deref()),
    })
        .await
        .map_err(|error| error.to_string())??;
    if GENERATION.load(Ordering::Acquire) != generation {
        // Closed (or opened again) while it was being built.
        // SAFETY: the retained pointer `build_item` made, not used anywhere else.
        drop(unsafe { Retained::from_raw(item.get()) });
        return Err("cancelled".to_string());
    }
    let handle = item;
    on_main_thread(&app, Duration::from_millis(1500), move || {
        open_on_main(handle.get(), start, &frame, backdrop, &settings)
    })?
}

/// Moves the native player to where the page's player now is.
#[tauri::command]
pub fn native_player_set_frame(app: AppHandle, frame: Frame) -> Result<(), String> {
    app.run_on_main_thread(move || {
        let view = VIEW.load(Ordering::Acquire);
        let picture = LAYER.load(Ordering::Acquire);
        let web_view = WEB_VIEW.load(Ordering::Acquire);
        if view.is_null() || picture.is_null() || web_view.is_null() {
            return;
        }
        // SAFETY: all are live while stored; main thread.
        unsafe {
            apply_frame(view, picture, web_view, &frame);
        }
    })
    .map_err(|error| error.to_string())
}

/// Floats the native player's video over the app (`on`), or brings it back into the page.
#[tauri::command]
pub async fn native_player_set_pip(app: AppHandle, on: bool) -> Result<(), String> {
    on_main_thread(&app, Duration::from_millis(1500), move || set_pip_on_main(on))?
}

/// Closes the native player and returns where it had got to, in seconds.
#[tauri::command]
pub async fn native_player_close(app: AppHandle) -> Result<f64, String> {
    on_main_thread(&app, Duration::from_millis(1500), close_on_main)
}

/// One line on how the native player is doing, or `closed`.
#[tauri::command]
pub async fn native_player_status(app: AppHandle) -> Result<String, String> {
    on_main_thread(&app, Duration::from_millis(1500), status_on_main)
}

/// How the native player is doing in full, or none when it is closed.
#[tauri::command]
pub async fn native_player_state(app: AppHandle) -> Result<Option<PlayerState>, String> {
    on_main_thread(&app, Duration::from_millis(500), state_on_main)
}

#[tauri::command]
pub fn native_player_play(app: AppHandle) -> Result<(), String> {
    app.run_on_main_thread(play_on_main).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn native_player_pause(app: AppHandle) -> Result<(), String> {
    app.run_on_main_thread(pause_on_main).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn native_player_seek(app: AppHandle, seconds: f64) -> Result<(), String> {
    app.run_on_main_thread(move || seek_on_main(seconds)).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn native_player_set_rate(app: AppHandle, rate: f64) -> Result<(), String> {
    app.run_on_main_thread(move || set_rate_on_main(rate)).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn native_player_set_volume(app: AppHandle, volume: f64, muted: bool) -> Result<(), String> {
    app.run_on_main_thread(move || set_volume_on_main(volume, muted))
        .map_err(|error| error.to_string())
}

/// What the native view looks like right now, for the log: whether it is where it should be and showing.
fn probe_on_main() -> String {
    let view = VIEW.load(Ordering::Acquire);
    let layer = LAYER.load(Ordering::Acquire);
    let web_view = WEB_VIEW.load(Ordering::Acquire);
    if view.is_null() || layer.is_null() || web_view.is_null() {
        return "no player".to_string();
    }
    // SAFETY: all three are live while stored; main thread.
    unsafe {
        let hidden: Bool = msg_send![view, isHidden];
        let alpha: f64 = msg_send![view, alpha];
        let frame: CGRect = msg_send![view, frame];
        let window: *mut AnyObject = msg_send![view, window];
        let ready: Bool = msg_send![layer, isReadyForDisplay];
        let web_opaque: Bool = msg_send![web_view, isOpaque];
        format!(
            "view hidden={} alpha={:.1} frame={:.0}x{:.0}@{:.0},{:.0} inWindow={} readyForDisplay={} webViewOpaque={}",
            hidden.as_bool(),
            alpha,
            frame.size.width,
            frame.size.height,
            frame.origin.x,
            frame.origin.y,
            !window.is_null(),
            ready.as_bool(),
            web_opaque.as_bool(),
        )
    }
}

/// What the native view looks like right now (for the log).
#[tauri::command]
pub async fn native_player_probe(app: AppHandle) -> Result<String, String> {
    on_main_thread(&app, Duration::from_millis(500), probe_on_main)
}

/// Shows the video on the lock screen and in Control Center, with its buttons.
#[tauri::command]
pub async fn native_player_now_playing(
    app: AppHandle,
    title: String,
    artist: String,
    artwork_url: Option<String>,
) -> Result<(), String> {
    // Before any of its classes are asked for.
    if media_player().is_null() {
        return Err("MediaPlayer could not be loaded".to_string());
    }
    let number = on_main_thread(&app, Duration::from_millis(500), move || {
        drop(take(&ARTWORK));
        if let Ok(mut shown) = NOW_PLAYING.lock() {
            *shown = Some((title, artist));
        }
        if !COMMANDS_ADDED.swap(true, Ordering::AcqRel) {
            add_remote_commands();
        }
        enable_remote_commands(true);
        publish_now_playing(None);
        SHOWN.fetch_add(1, Ordering::AcqRel) + 1
    })?;
    let Some(url) = artwork_url else {
        return Ok(());
    };
    let image = tauri::async_runtime::spawn_blocking(move || load_image(&url))
        .await
        .map_err(|error| error.to_string())?;
    if let Some(image) = image {
        app.run_on_main_thread(move || show_artwork(image, number))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
