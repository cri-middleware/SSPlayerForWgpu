//! The "ffi" face: the C ABI over the Rust API, for C/C++
//! hosts on DX12 / Vulkan / Metal.
//!
//! **This module is a translation layer and nothing else.** Every entry point
//! does the same three things: validate the C arguments, convert them to Rust
//! types, and call [`NativeHost`] (the wgpu host) or [`SSPlayer`]
//! (playback). No rendering or playback logic lives here — when something needs
//! doing it belongs in `host.rs` or `player.rs`, where the Rust API gets it too.
//!
//! Raw window handles cannot cross the ABI as Rust traits, so the
//! caller fills in a flat [`SsWindowHandle`] (HWND / NSView / CAMetalLayer /
//! Xlib / Wayland) which `surface_target` turns into what wgpu wants.
//!
//! **Two handles, not one.** `ss_scene_t` is the window — surface, device,
//! renderer, scene — and `ss_player_t` is one character drawn into it. Fusing
//! them would make a second character in one window need a second surface, and
//! the two would clear and present over each other.
//!
//! Conventions:
//! * Status is `int32_t`: `SS_OK` (0), positive = an `ssruntime` error code
//!   (same numbering as the SDK's C-API), negative = a player/host error.
//!   [`ss_last_error`] carries the human-readable detail.
//! * No entry point unwinds: the workspace builds with `panic = "abort"`.
//! * Nothing here retains the window; the caller must keep it (and its layer)
//!   alive until [`ss_scene_destroy`].

use crate::events::{SignalValue, SsEvent};
use crate::fit::{Align, Fit, Placement, Rect};
use crate::host::{NativeHost, NativeHostConfig, PlayerId};
use crate::player::{BlendOp, CrowdMember, MissingKind, OverridePriority, PlaybackDirection, PlaybackStyle, SSPlayer};
use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::num::NonZeroIsize;
use std::ptr::NonNull;
use wgpu::rwh;

// --- status codes ---------------------------------------------------------

/// Success.
pub const SS_OK: i32 = 0;
/// A pointer argument was null, a string was not UTF-8, or a value was out of range.
pub const SS_ERROR_INVALID_ARGUMENT: i32 = -1;
/// wgpu could not provide what was asked for (no adapter/device, surface creation
/// or presentation failed).
pub const SS_ERROR_GPU: i32 = -2;

// --- window handle kinds --------------------------------------------------

/// Win32 `HWND` (+ optional `HINSTANCE` in `display`).
pub const SS_WINDOW_WIN32: u32 = 0;
/// macOS `NSView*`. wgpu attaches (or reuses) the view's `CAMetalLayer`; must be
/// passed from the main thread.
pub const SS_WINDOW_APPKIT: u32 = 1;
/// macOS `CAMetalLayer*` directly. Apple targets only.
pub const SS_WINDOW_METAL_LAYER: u32 = 2;
/// X11 `Window` XID in `window`, `Display*` in `display`, screen in `screen`.
pub const SS_WINDOW_XLIB: u32 = 3;
/// Wayland `wl_surface*` in `window`, `wl_display*` in `display`.
pub const SS_WINDOW_WAYLAND: u32 = 4;

// --- backends -------------------------------------------------------------

/// Let wgpu pick the platform's primary backend.
pub const SS_BACKEND_AUTO: u32 = 0;
/// Force Direct3D 12 (Windows).
pub const SS_BACKEND_DX12: u32 = 1;
/// Force Metal (macOS / iOS).
pub const SS_BACKEND_METAL: u32 = 2;
/// Force Vulkan (Linux / Windows / Android).
pub const SS_BACKEND_VULKAN: u32 = 3;

// --- C structs ------------------------------------------------------------

/// A platform window, flattened for the ABI. Which fields are read depends on
/// `kind` (`SS_WINDOW_*`); unused ones must be null/zero.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsWindowHandle {
    /// One of the `SS_WINDOW_*` constants.
    pub kind: u32,
    /// X11 screen number. Ignored unless `kind` is `SS_WINDOW_XLIB`.
    pub screen: i32,
    /// Win32: `HWND`. AppKit: `NSView*`. Metal: `CAMetalLayer*`.
    /// Xlib: the `Window` XID cast to a pointer. Wayland: `wl_surface*`.
    pub window: *mut c_void,
    /// Win32: `HINSTANCE` (may be null). Xlib: `Display*`. Wayland: `wl_display*`.
    /// Unused otherwise.
    pub display: *mut c_void,
}

/// Everything `ss_scene_create` needs: where to draw, how big, and how to clear.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsSceneDesc {
    /// Target window/layer.
    pub window: SsWindowHandle,
    /// One of the `SS_BACKEND_*` constants; any other value makes
    /// `ss_scene_create` fail.
    pub backend: u32,
    /// Drawable size in **pixels** (not points — scale by the display factor).
    /// A size past the device's `max_texture_dimension_2d` draws at that limit.
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// Clear colour, straight RGBA in 0..1. The window stays opaque whatever the
    /// alpha.
    pub clear_color: [f32; 4],
    /// Allocate a depth/stencil buffer so mask parts rasterise. With
    /// `false` the scene runs without masking, exactly as if the host attached
    /// no stencil.
    pub enable_mask: bool,
    /// Whether the render target is Y-down. A window's swapchain is not: pass
    /// `false`, and `true` draws upside down. Player coordinates
    /// (`ss_player_set_transform`) run downward either way.
    pub y_down: bool,
}

/// What the last frame cost, flattened for the ABI.
///
/// `gpu_pass_time_ns` is 0 when the adapter has no timestamp query, or before
/// the first measurement has come back — it is read without stalling the
/// pipeline, so it lags a frame or two.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SsSceneStats {
    /// Players that contributed geometry this frame.
    pub players: u32,
    /// Primitives in the frame: parts, shape fans and effect particles.
    pub prims: u32,
    /// Draw calls recorded. The gap from `prims` is draw-call merging headroom.
    pub draw_calls: u32,
    /// Players faded as one layer this frame (`ss_scene_set_group_alpha`), each
    /// a render pass and a window-sized layer of its own.
    pub group_layers: u32,
    /// Bytes written to the frame's storage buffers.
    pub uploaded_bytes: u64,
    /// GPU time for the last timed render pass, in nanoseconds. 0 = no reading.
    pub gpu_pass_time_ns: u64,
}

/// One copy of a player in a crowd: where it stands, in `ss_player_set_transform`
/// terms and composed under that, and its alpha (0..1) and tint (`0xRRGGBB`),
/// each multiplied into the player's own. `{0, 0, 1, 1, 0, 1, 0xFFFFFF}` stands
/// where the player does, unchanged.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsCrowdMember {
    pub x: f32,
    /// Measured downward, as `ss_player_set_transform`'s is.
    pub y: f32,
    pub scale_x: f32,
    pub scale_y: f32,
    /// Radians.
    pub rotation: f32,
    pub alpha: f32,
    pub tint: u32,
}

/// The most members `ss_player_set_crowd` takes.
pub const SS_MAX_CROWD_MEMBERS: u32 = 4096;
const _: () = assert!(SS_MAX_CROWD_MEMBERS as usize == crate::MAX_CROWD_MEMBERS);

/// One atlas a pack asks for, flattened for the ABI. What
/// `ss_player_texture_at` fills in.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsTextureRef {
    /// The key `ss_scene_add_texture` / `ss_scene_add_texture_png` expects for
    /// this image.
    ///
    /// An identity for the **image**, not for the cellmap that names it: some
    /// tools name the atlas `spritemap1.png` in every project they export, so two packs
    /// name their atlas alike, and a key made from the cellmap's hash alone would
    /// let the second draw the first one's atlas. Two packs that really do share a
    /// file still share this, and so still share one upload.
    pub key: u32,
    /// `true` when the image rides inside the `.ssab` (embedded mode): the pack
    /// supplies it on the next `ss_scene_update` and the host loads nothing.
    pub embedded: bool,
    /// The image path the exporter wrote, **relative to the `.ssab`'s own
    /// directory** — join it with the directory the file was read from.
    ///
    /// Owned by the scene and valid until the next `ss_player_texture_at` on it;
    /// copy it if you need to keep it. Never null.
    pub path: *const c_char,
}

/// Something a load needed and did not get, flattened for the ABI.
/// What `ss_player_missing_at` fills in.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsMissingAsset {
    /// `SS_MISSING_TEXTURE` or `SS_MISSING_PACK`.
    pub kind: u32,
    /// For a texture, the slot a draw batch will ask for — an id inside the
    /// pack, not the key `ss_scene_add_texture` takes. Zero for a pack, whose
    /// identity is its name. Match a missing atlas by `name`; this is for logs.
    pub slot: u32,
    /// The path asked for, or the pack's name.
    ///
    /// For a texture this is the path the exporter wrote, **relative to its
    /// pack's directory** — the walk hands the loader bare names and never
    /// builds a full path, so no full path exists to report. Join it
    /// onto the directory of what you passed `ss_player_load` if you want one.
    ///
    /// Owned by the scene and valid until the next `ss_player_missing_at` on it;
    /// copy it if you need to keep it. Never null.
    pub name: *const c_char,
}

/// What kind of thing an `ss_event_data_t` is; read it before the payload.
pub const SS_EVENT_USER_DATA: u32 = 0;
/// See `SS_EVENT_USER_DATA`.
pub const SS_EVENT_SIGNAL: u32 = 1;
/// See `SS_EVENT_USER_DATA`.
pub const SS_EVENT_AUDIO: u32 = 2;

/// One timeline event, flattened for the ABI.
///
/// The three kinds share one struct rather than a real union, because a union
/// across the ABI costs the caller a cast for no gain at this size. `kind` says
/// which fields carry anything; the rest are zeroed.
///
/// `text` is owned by the scene and valid until the next `ss_player_event_at`
/// on it — copy it if you need to keep it. Never null.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsEventData {
    /// One of the `SS_EVENT_*` constants.
    pub kind: u32,
    /// Which part raised it.
    pub part_index: u32,
    /// The frame the key is **authored** on, which is not necessarily the frame
    /// the tick landed on: one update can step across several frames and reports
    /// every key in between, so this is the only way to tell them apart.
    pub frame_no: u32,
    /// The source on the track stack that fired it, as `ss_player_track_main_source`
    /// and `ss_player_add_track_source` name it. By default only track 0's main
    /// source fires; this tells events apart once another source has opted in
    /// with `ss_player_set_source_event_threshold`.
    pub source: u32,

    /// UserData: whether the animator filled each optional field in. Unset is
    /// not the same as zero, which is what these distinguish.
    pub has_integer: bool,
    pub has_rect: bool,
    pub has_point: bool,
    pub has_text: bool,
    /// UserData, when `has_integer`.
    pub integer: i32,
    /// UserData, when `has_rect`: `[left, top, right, bottom]` — four edges, not origin+size.
    pub rect: [f32; 4],
    /// UserData, when `has_point`.
    pub point: [f32; 2],

    /// UserData's `str` (when `has_text`), Signal's `command_id`, or Audio's
    /// `sound_name`. Empty for the kinds that have none.
    pub text: *const c_char,

    /// Signal: how many parameters `ss_player_event_signal_param_at` will serve.
    pub param_count: u32,

    /// Audio: addresses the `SoundList` and the `SoundFile` within it.
    pub sound_list_name_hash: u32,
    pub sound_name_hash: u32,
    /// Audio: how many times to play. A count, never zero — SpriteStudio has no
    /// infinite audio loop.
    pub loop_num: i32,
}

/// Which field of an `ss_signal_param_data_t` carries the value.
pub const SS_SIGNAL_VALUE_NONE: u32 = 0;
/// See `SS_SIGNAL_VALUE_NONE`.
pub const SS_SIGNAL_VALUE_BOOL: u32 = 1;
/// A choice from a list, as its index. See `SS_SIGNAL_VALUE_NONE`.
pub const SS_SIGNAL_VALUE_INDEX: u32 = 2;
/// See `SS_SIGNAL_VALUE_NONE`.
pub const SS_SIGNAL_VALUE_INTEGER: u32 = 3;
/// See `SS_SIGNAL_VALUE_NONE`.
pub const SS_SIGNAL_VALUE_FLOATING: u32 = 4;
/// See `SS_SIGNAL_VALUE_NONE`.
pub const SS_SIGNAL_VALUE_TEXT: u32 = 5;

/// One signal parameter, flattened for the ABI. `value_type` says which field
/// to read; `SS_SIGNAL_VALUE_NONE` means the parameter exists but was left
/// unset.
///
/// `id` and `text` are owned by the scene and valid until the next
/// `ss_player_event_signal_param_at` on it. Never null.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsSignalParamData {
    pub id: *const c_char,
    /// One of the `SS_SIGNAL_VALUE_*` constants.
    pub value_type: u32,
    /// When `value_type` is `BOOL`.
    pub bool_value: bool,
    /// When `value_type` is `INDEX` or `INTEGER`.
    pub int_value: i32,
    /// When `value_type` is `FLOATING`.
    pub float_value: f32,
    /// When `value_type` is `TEXT`.
    pub text: *const c_char,
}

/// An atlas that did not load. The parts using it draw against the white
/// fallback, so they appear as silhouettes.
pub const SS_MISSING_TEXTURE: u32 = 0;
/// An animation pack that did not load. The instance parts playing it do not appear.
pub const SS_MISSING_PACK: u32 = 1;

/// Scale the content box until it fits entirely inside the view.
pub const SS_FIT_CONTAIN: u32 = 0;
/// Scale until the content box covers the view. The spill is not clipped — the
/// player has no scissor of its own.
pub const SS_FIT_COVER: u32 = 1;
/// No fit: scale 1, centred, and `scale` / `offset_x` / `offset_y` are the whole
/// placement.
pub const SS_FIT_NONE: u32 = 2;

/// Which point of the content box lands on the matching point of the view. On
/// the vertical axis, "top" is the top of the **screen**.
pub const SS_ALIGN_CENTER: u32 = 0;
pub const SS_ALIGN_TOP: u32 = 1;
pub const SS_ALIGN_BOTTOM: u32 = 2;
pub const SS_ALIGN_LEFT: u32 = 3;
pub const SS_ALIGN_RIGHT: u32 = 4;
pub const SS_ALIGN_TOP_LEFT: u32 = 5;
pub const SS_ALIGN_TOP_RIGHT: u32 = 6;
pub const SS_ALIGN_BOTTOM_LEFT: u32 = 7;
pub const SS_ALIGN_BOTTOM_RIGHT: u32 = 8;

/// A box in player-local units — the space `ss_player_part_transform` reports
/// in, with `y` downward.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SsRect {
    pub x: f32,
    /// Low edge on y, which is the **top** edge on screen.
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Everything `ss_player_fit_into` needs.
///
/// **Zero-initialising this is not the default placement** — it would ask for
/// scale 0, which draws nothing. Call `ss_placement_default` first and change
/// what you mean to change.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SsPlacement {
    /// One of the `SS_FIT_*` constants.
    pub fit: u32,
    /// One of the `SS_ALIGN_*` constants.
    pub align: u32,
    /// The box to fit. Read only when `has_frame` is true; otherwise the
    /// animation's authored canvas is used (`ss_player_canvas_rect`).
    pub frame: SsRect,
    pub has_frame: bool,
    /// Pixels from the aligned position, applied **after** the fit.
    pub offset_x: f32,
    /// See `offset_x`.
    pub offset_y: f32,
    /// A multiplier **on top of** the fit's scale, not a replacement for it.
    pub scale: f32,
    /// Mirror horizontally. The alignment follows the flip.
    pub flip_x: bool,
    /// Mirror vertically.
    pub flip_y: bool,
    /// Passed through to the placement untouched; rotation has no part in the
    /// fit itself.
    pub rotation: f32,
}

/// What `ss_player_fit_into` wrote, in `ss_player_set_transform` terms: pixels
/// from the **view centre**, `y` downward.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SsPlaced {
    pub x: f32,
    pub y: f32,
    pub scale_x: f32,
    pub scale_y: f32,
}

/// Opaque scene handle: one window's [`NativeHost`], the player handles it has
/// issued, and the buffers backing the strings its players hand back to C.
pub struct SsScene {
    host: NativeHost,
    /// Every handle this scene created, alive until the scene is destroyed.
    ///
    /// `ss_player_destroy` deliberately does **not** free the box: a handle that
    /// outlives its player then resolves to "no such player" instead of reading
    /// freed memory, so a double destroy — the easy mistake — is a safe no-op.
    handles: Vec<*mut SsPlayer>,
    name_scratch: CString,
    /// Backs `ss_player_cellmap_texture_name`, apart from `name_scratch` so a
    /// caller holding an animation name can walk the replaceable names.
    texture_name_scratch: CString,
    /// Backs `ss_player_texture_at`'s `path`. Separate from `name_scratch` so the
    /// two "valid until the next call" contracts do not invalidate each other:
    /// walking a pack's textures and its animation names interleaved is normal.
    path_scratch: CString,
    /// Backs `ss_player_missing_at`'s `name`, for the same reason `path_scratch`
    /// is separate: a caller walking the missing list while reading texture paths
    /// must not have one invalidate the other.
    missing_scratch: CString,
    /// Backs `ss_player_event_at`'s `text`, and the two below back
    /// `ss_player_event_signal_param_at`. Three separate slots for the same
    /// reason the ones above are separate: reading an event's payload must not
    /// invalidate the parameter a caller is part-way through walking.
    ///
    /// [`CScratch`] rather than `CString`, unlike the three above: these three
    /// are on the frame path — a host drains the event list every tick — and the
    /// ones above are walked once, after a load.
    event_text_scratch: CScratch,
    param_id_scratch: CScratch,
    param_text_scratch: CScratch,
    /// Back `ss_player_current_animation`, `ss_player_part_name`,
    /// `ss_player_cellmap_name` and `ss_player_cell_name`, one each: a caller
    /// hands a cellmap name straight back to `ss_player_cell_name` while walking
    /// its cells, and a shared buffer would free that argument under it.
    current_scratch: CString,
    part_name_scratch: CString,
    cellmap_name_scratch: CString,
    cell_name_scratch: CString,
}

/// A NUL-terminated string handed back to C, refilled in place.
///
/// `CString` cannot be refilled: assigning a new one frees the old buffer and
/// allocates another, which is an allocation per call on a path called once per
/// event per frame. The bytes live in a `Vec` that keeps its capacity instead,
/// so a steady stream of events reuses one buffer.
#[derive(Default)]
struct CScratch(Vec<u8>);

impl CScratch {
    /// Refill with `s`, and return a pointer good until the next call on this
    /// slot — the same contract the `CString` fields carry.
    ///
    /// A string with an interior NUL comes back empty: C cannot be handed the
    /// tail past a NUL, and quietly delivering only the head would be a different
    /// string wearing the right name.
    fn set(&mut self, s: &str) -> *const c_char {
        self.0.clear();
        if !s.as_bytes().contains(&0) {
            self.0.extend_from_slice(s.as_bytes());
        }
        self.0.push(0);
        self.0.as_ptr().cast()
    }
}

/// Opaque player handle: which scene, and which player within it.
///
/// Not a pointer into the scene's player list. That list moves as it grows, and
/// slots are reused, so the id carries a generation and every call re-resolves it.
pub struct SsPlayer {
    scene: *mut SsScene,
    id: PlayerId,
}

// --- last error -----------------------------------------------------------

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

fn set_last_error(msg: impl Into<Vec<u8>>) {
    let msg = CString::new(msg).unwrap_or_default();
    LAST_ERROR.with(|slot| *slot.borrow_mut() = msg);
}

fn fail(code: i32, msg: impl Into<Vec<u8>>) -> i32 {
    set_last_error(msg);
    code
}

/// The message for the most recent failure **on this thread**.
///
/// The returned string is owned by the library and stays valid until the next
/// failing call on the same thread. Never null; empty when nothing has failed.
///
/// # Safety
/// The caller must not free the pointer or use it past the next library call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| slot.borrow().as_ptr())
}

/// This library's version.
///
/// The string is static and owned by the library. Never null.
#[unsafe(no_mangle)]
pub extern "C" fn ss_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// The SpriteStudio-SDK version whose runtime this library links, written as
/// its release tag (`v7.0.0`), or `local` from a plain `cargo build`. The
/// release zips carry the same string in `lib/VERSION`.
///
/// The string is static and owned by the library. Never null.
#[unsafe(no_mangle)]
pub extern "C" fn ss_sdk_version() -> *const c_char {
    concat!(env!("SSPLAYER_SDK_VERSION"), "\0").as_ptr().cast()
}

// --- argument conversion --------------------------------------------------

/// Borrow the scene behind a caller-supplied player handle.
///
/// # Safety
/// `handle` must be null or a handle from `ss_scene_create_player` whose scene
/// is still alive.
unsafe fn scene_of<'a>(handle: *mut SsPlayer) -> Option<(&'a mut SsScene, PlayerId)> {
    let handle = unsafe { handle.as_mut() }?;
    let scene = unsafe { handle.scene.as_mut() }?;
    Some((scene, handle.id))
}

/// Borrow the player behind a caller-supplied handle, or `None` if it has been
/// destroyed (a stale handle resolves, it does not dangle).
///
/// # Safety
/// As [`scene_of`].
unsafe fn player<'a>(handle: *mut SsPlayer) -> Option<&'a mut SSPlayer> {
    let (scene, id) = unsafe { scene_of(handle) }?;
    scene.host.player_mut(id)
}

/// Borrow a NUL-terminated UTF-8 string argument.
///
/// # Safety
/// `s` must be null or point at a NUL-terminated string.
unsafe fn c_str<'a>(s: *const c_char) -> Option<&'a str> {
    if s.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(s) }.to_str().ok()
}

/// Borrow an *optional* string argument, where null means "the default" rather
/// than a mistake — so a bad encoding is still reported instead of silently
/// becoming the default.
///
/// # Safety
/// As [`c_str`].
unsafe fn optional_c_str<'a>(s: *const c_char) -> Result<Option<&'a str>, &'static str> {
    if s.is_null() {
        return Ok(None);
    }
    unsafe { c_str(s) }.map(Some).ok_or("string is not UTF-8")
}

fn backend_bits(backend: u32) -> Option<wgpu::Backends> {
    match backend {
        SS_BACKEND_AUTO => Some(wgpu::Backends::PRIMARY),
        SS_BACKEND_DX12 => Some(wgpu::Backends::DX12),
        SS_BACKEND_METAL => Some(wgpu::Backends::METAL),
        SS_BACKEND_VULKAN => Some(wgpu::Backends::VULKAN),
        _ => None,
    }
}

/// Turn the flat C window handle into the surface target wgpu takes.
///
/// # Safety
/// `handle` must describe a live window/layer of the advertised `kind`, which
/// must outlive the surface built from the returned target.
unsafe fn surface_target(handle: &SsWindowHandle) -> Result<wgpu::SurfaceTargetUnsafe, String> {
    // A CAMetalLayer has no raw-window-handle representation, so it takes wgpu's
    // dedicated target instead of the RawHandle pair below.
    #[cfg(target_vendor = "apple")]
    if handle.kind == SS_WINDOW_METAL_LAYER {
        if handle.window.is_null() {
            return Err("CAMetalLayer* is null".into());
        }
        return Ok(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(handle.window));
    }

    let window_ptr = NonNull::new(handle.window).ok_or("window handle is null")?;

    let (display, window) = match handle.kind {
        SS_WINDOW_WIN32 => {
            let hwnd = NonZeroIsize::new(handle.window as isize).ok_or("HWND is null")?;
            let mut win = rwh::Win32WindowHandle::new(hwnd);
            win.hinstance = NonZeroIsize::new(handle.display as isize);
            (rwh::RawDisplayHandle::Windows(rwh::WindowsDisplayHandle::new()), rwh::RawWindowHandle::Win32(win))
        }
        SS_WINDOW_APPKIT => (rwh::RawDisplayHandle::AppKit(rwh::AppKitDisplayHandle::new()), rwh::RawWindowHandle::AppKit(rwh::AppKitWindowHandle::new(window_ptr))),
        SS_WINDOW_XLIB => {
            let display = NonNull::new(handle.display);
            (rwh::RawDisplayHandle::Xlib(rwh::XlibDisplayHandle::new(display, handle.screen)), rwh::RawWindowHandle::Xlib(rwh::XlibWindowHandle::new(handle.window as usize as _)))
        }
        SS_WINDOW_WAYLAND => {
            let display = NonNull::new(handle.display).ok_or("wl_display* is null")?;
            (rwh::RawDisplayHandle::Wayland(rwh::WaylandDisplayHandle::new(display)), rwh::RawWindowHandle::Wayland(rwh::WaylandWindowHandle::new(window_ptr)))
        }
        other => return Err(format!("window kind {other} is not supported on this platform (see SS_WINDOW_*)")),
    };
    Ok(wgpu::SurfaceTargetUnsafe::RawHandle { raw_display_handle: Some(display), raw_window_handle: window })
}

// --- lifecycle ------------------------------------------------------------

/// Create a scene that renders into the window described by `desc`.
///
/// Returns null on failure; call `ss_last_error` for the reason. The window (and
/// its layer, on macOS) must stay alive until `ss_scene_destroy`.
///
/// A scene holds no player of its own — add them with `ss_scene_create_player`,
/// as many as the window should show.
///
/// # Safety
/// `desc` must point at a valid `ss_scene_desc_t` whose window handle is live
/// and matches its `kind`. On macOS this must be called from the main thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_create(desc: *const SsSceneDesc) -> *mut SsScene {
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        set_last_error("desc is null");
        return std::ptr::null_mut();
    };
    let target = match unsafe { surface_target(&desc.window) } {
        Ok(target) => target,
        Err(msg) => {
            set_last_error(msg);
            return std::ptr::null_mut();
        }
    };
    let Some(backends) = backend_bits(desc.backend) else {
        set_last_error(format!("backend {} is not an SS_BACKEND_* value", desc.backend));
        return std::ptr::null_mut();
    };
    let config = NativeHostConfig { backends, width: desc.width, height: desc.height, clear_color: desc.clear_color, enable_mask: desc.enable_mask, y_down: desc.y_down };

    // SAFETY: forwarded from this function's contract — the caller keeps the
    // window alive until `ss_scene_destroy`.
    match unsafe { NativeHost::new(target, &config) } {
        Ok(host) => Box::into_raw(Box::new(SsScene {
            host,
            handles: Vec::new(),
            name_scratch: CString::default(),
            texture_name_scratch: CString::default(),
            path_scratch: CString::default(),
            missing_scratch: CString::default(),
            event_text_scratch: CScratch::default(),
            param_id_scratch: CScratch::default(),
            param_text_scratch: CScratch::default(),
            current_scratch: CString::default(),
            part_name_scratch: CString::default(),
            cellmap_name_scratch: CString::default(),
            cell_name_scratch: CString::default(),
        })),
        Err(msg) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
    }
}

/// Destroy a scene, its players and its wgpu resources. Null is a no-op.
///
/// **Every `ss_player_t` this scene issued becomes invalid**, including handles
/// the caller still holds — using one afterwards reads freed memory. Drop them
/// with the scene.
///
/// # Safety
/// `handle` must come from `ss_scene_create` and must not be used afterwards,
/// nor must any player handle it created.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_destroy(handle: *mut SsScene) {
    if handle.is_null() {
        return;
    }
    let scene = unsafe { Box::from_raw(handle) };
    for player in &scene.handles {
        drop(unsafe { Box::from_raw(*player) });
    }
    drop(scene);
}

/// Add a player to `scene` and return its handle, or null if `scene` is null.
///
/// One scene draws any number of players, in ascending `ss_player_set_order`.
/// They share the window's device, renderer and atlas textures, so the second
/// character of a pack costs no upload and no extra pipeline.
///
/// The handle stays valid until `ss_player_destroy` or `ss_scene_destroy`.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_create_player(scene: *mut SsScene) -> *mut SsPlayer {
    let Some(scene_ref) = (unsafe { scene.as_mut() }) else {
        set_last_error("scene is null");
        return std::ptr::null_mut();
    };
    let id = scene_ref.host.create_player();
    let handle = Box::into_raw(Box::new(SsPlayer { scene, id }));
    scene_ref.handles.push(handle);
    handle
}

/// Remove a player from its scene. Null, or a handle already destroyed, is a
/// safe no-op — the handle itself stays allocated until the scene goes.
///
/// # Safety
/// `handle` must be null or come from `ss_scene_create_player` on a scene that
/// is still alive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_destroy(handle: *mut SsPlayer) {
    if let Some((scene, id)) = unsafe { scene_of(handle) } {
        scene.host.destroy_player(id);
    }
}

/// How many players `scene` currently holds.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_player_count(scene: *mut SsScene) -> u32 {
    unsafe { scene.as_ref() }.map(|s| s.host.player_count() as u32).unwrap_or(0)
}

// --- resources ------------------------------------------------------------

/// Load a `.ssab` from `path` **and everything it depends on**, then select it.
///
/// The whole of loading in one call: the pack, both of its texture tables in
/// either export mode, and the sibling packs its instance parts play from,
/// transitively. Nothing is left for the caller to discover — no
/// `ss_player_texture_at` loop, no `ss_scene_add_texture_png` per atlas.
///
/// ```c
/// ss_player_load(player, "assets/Instance.ssab");
/// ss_player_set_animation(player, "anime_1");
/// ss_player_play(player);
/// ```
///
/// Everything the pack names is resolved against **the `.ssab`'s own directory**,
/// which is what the exporter wrote those paths relative to. Atlases reach the
/// GPU on the next `ss_scene_update`, the same moment an embedded pack's do.
///
/// A host whose assets are not files — a pack file, an archive, a platform asset
/// manager — keeps using `ss_player_load_ssab` plus `ss_scene_add_texture_png`,
/// which is why those remain.
///
/// # Safety
/// `path` must be a NUL-terminated UTF-8 string. It is not retained beyond the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_load(handle: *mut SsPlayer, path: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(path) = (unsafe { c_str(path) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "path is null or not UTF-8") };
    match player.load(path) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("{path}: {e}")),
    }
}

/// Register an `.ssab` pack under `pack_name` without changing what plays.
///
/// Every pack an animation can reference must be registered before
/// `ss_player_set_animation`, since external instance parts resolve by pack
/// name. Embedded-mode packs also carry their atlases; those are decoded and
/// uploaded on the next `ss_scene_update`.
///
/// # Safety
/// `pack_name` must be a NUL-terminated UTF-8 string and `data` must point at
/// `len` readable bytes. Neither is retained beyond the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_add_ssab(handle: *mut SsPlayer, pack_name: *const c_char, data: *const u8, len: usize) -> i32 {
    unsafe { load_pack(handle, pack_name, data, len, false) }
}

/// Register `pack_name` and make it the pack `ss_player_set_animation` selects from.
///
/// # Safety
/// As `ss_player_add_ssab`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_load_ssab(handle: *mut SsPlayer, pack_name: *const c_char, data: *const u8, len: usize) -> i32 {
    unsafe { load_pack(handle, pack_name, data, len, true) }
}

/// Shared body of `ss_player_add_ssab` / `ss_player_load_ssab`.
///
/// # Safety
/// As `ss_player_add_ssab`.
unsafe fn load_pack(handle: *mut SsPlayer, pack_name: *const c_char, data: *const u8, len: usize, main: bool) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(pack) = (unsafe { c_str(pack_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "pack_name is null or not UTF-8") };
    if data.is_null() || len == 0 {
        return fail(SS_ERROR_INVALID_ARGUMENT, "ssab data is empty");
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let result = if main { player.load_ssab(pack, bytes) } else { player.add_ssab(pack, bytes) };
    match result {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("{pack}: {e}")),
    }
}

/// Supply a texture for a reference-mode pack under `ss_texture_ref_t.key` — what
/// `ss_player_texture_at` reports for the atlas. It identifies the image, not the
/// cell map hash in `DrawBatch.texture_hash`. `rgba` is
/// straight-alpha RGBA8, `width * height * 4` bytes; it is premultiplied on the
/// way to the GPU.
///
/// Registered on the **scene**, because the texture map is device-scoped: every
/// player in the window sees it, and a pack shown five times is uploaded once.
/// Embedded-mode packs need no call — their atlases load with the
/// pack.
///
/// Fails with `SS_ERROR_INVALID_ARGUMENT`, uploading nothing, when the device
/// cannot hold the texture: wider or taller than its `max_texture_dimension_2d`
/// (8192 on the device this library asks for), or empty.
///
/// # Safety
/// `rgba` must point at `width * height * 4` readable bytes. It is not retained.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_add_texture(scene: *mut SsScene, key: u32, rgba: *const u8, width: u32, height: u32) -> i32 {
    let Some(scene) = (unsafe { scene.as_mut() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "scene is null") };
    if rgba.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "texture is empty");
    }
    if let Some(why) = scene.host.texture_extent_error(width, height) {
        return fail(SS_ERROR_INVALID_ARGUMENT, why);
    }
    // Inside the device's limit, so the product cannot overflow.
    let len = (width as usize) * (height as usize) * 4;
    scene.host.upload_texture(key, unsafe { std::slice::from_raw_parts(rgba, len) }, width, height);
    SS_OK
}

/// `ss_scene_add_texture` from **encoded** image bytes (PNG) instead of raw RGBA:
/// the library decodes, premultiplies and uploads.
///
/// It carries a PNG decoder for embedded packs anyway, so a C host
/// showing a reference-mode `.ssab` does not have to bring ImageIO / WIC /
/// libpng along just to hand the pixels over. Reading the file is still the
/// host's job — nothing here opens one.
///
/// Fails with `SS_ERROR_INVALID_ARGUMENT` when the bytes do not decode, or
/// decode to an image the device cannot hold (see `ss_scene_add_texture`).
///
/// # Safety
/// `data` must point at `len` readable bytes. It is not retained.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_add_texture_png(scene: *mut SsScene, key: u32, data: *const u8, len: usize) -> i32 {
    let Some(scene) = (unsafe { scene.as_mut() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "scene is null") };
    if data.is_null() || len == 0 {
        return fail(SS_ERROR_INVALID_ARGUMENT, "image is empty");
    }
    match scene.host.upload_texture_encoded(key, unsafe { std::slice::from_raw_parts(data, len) }) {
        Ok(()) => SS_OK,
        Err(msg) => fail(SS_ERROR_INVALID_ARGUMENT, msg),
    }
}

/// How many atlases a registered pack asks for. `pack_name` null
/// selects the main pack; 0 means nothing is registered under that name.
///
/// # Safety
/// `pack_name` must be null or a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_texture_count(handle: *mut SsPlayer, pack_name: *const c_char) -> u32 {
    let Some(player) = (unsafe { player(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return 0;
    };
    let pack = match unsafe { optional_c_str(pack_name) } {
        Ok(pack) => pack,
        Err(msg) => {
            set_last_error(msg);
            return 0;
        }
    };
    player.textures(pack).map(|textures| textures.len() as u32).unwrap_or(0)
}

/// Describe the `index`-th atlas of a registered pack, so a reference-mode host
/// knows *what* to load and *where the exporter put it*.
///
/// This is the half of texture supply only the `.ssab` can answer, and it is the
/// same shape the sibling players expose: register the pack, walk this list, and
/// for every entry whose `embedded` is false read
/// `<directory the .ssab came from>/<path>` and hand it to
/// `ss_scene_add_texture_png`. Embedded entries need no call at all.
///
/// `pack_name` null selects the main pack. Writes `out` and returns `SS_OK`, or
/// leaves it untouched and reports the reason.
///
/// # Safety
/// `pack_name` must be null or a NUL-terminated UTF-8 string, and `out` must
/// point at a writable `ss_texture_ref_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_texture_at(handle: *mut SsPlayer, pack_name: *const c_char, index: u32, out: *mut SsTextureRef) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let pack = match unsafe { optional_c_str(pack_name) } {
        Ok(pack) => pack,
        Err(msg) => return fail(SS_ERROR_INVALID_ARGUMENT, msg),
    };

    // Copied out before the scratch is touched: the borrow of the player ends
    // here, and `scene` is needed mutably to own the string handed back.
    let Some((texture, key)) = scene.host.player_mut(id).and_then(|player| {
        let texture = player.textures(pack)?.get(index as usize).cloned()?;
        let key = player.texture_key(pack, texture.slot);
        Some((texture, key))
    }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("no texture at index {index}"));
    };
    let Ok(path) = CString::new(texture.path) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "image path contains an interior NUL");
    };
    scene.path_scratch = path;
    unsafe { out.write(SsTextureRef { key, embedded: texture.embedded, path: scene.path_scratch.as_ptr() }) };
    SS_OK
}

/// Replace the texture a cellmap binds, on one player, from straight-alpha RGBA8
/// pixels — a costume change or dynamic expression, driven from the program
/// rather than the authoring data.
///
/// `pack_name` null selects the main pack. `cellmap_name` is a cellmap name or a
/// TextureChange target — one of the strings `ss_player_cellmap_texture_name`
/// lists. `rgba` is `width * height * 4` bytes and is premultiplied on the way to
/// the GPU; **passing `rgba` null restores** the cellmap to its original atlas
/// (`width` / `height` are then ignored). The swap is per player — another player
/// of the same pack is unaffected — and reaches the GPU on the next scene update.
///
/// The replacement should match the original atlas's size and cell layout: the
/// runtime's UVs stay in the original cellmap's pixel space, so a different
/// resolution samples a different region. One the device cannot hold fails
/// with `SS_ERROR_INVALID_ARGUMENT` and leaves the cellmap as it was (see
/// `ss_scene_add_texture`), as does a `cellmap_name` the pack does not list or a
/// `pack_name` the player does not hold. Restoring a cellmap that carries no
/// override succeeds and changes nothing.
///
/// # Safety
/// `pack_name` must be null or NUL-terminated UTF-8; `cellmap_name` must be
/// NUL-terminated UTF-8. When `rgba` is non-null it must point at
/// `width * height * 4` readable bytes; it is not retained.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_cellmap_texture(handle: *mut SsPlayer, pack_name: *const c_char, cellmap_name: *const c_char, rgba: *const u8, width: u32, height: u32) -> i32 {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    // Asked of the scene before the player is borrowed out of it: the pixels
    // reach the device only on the next update, where a refusal has no caller.
    let too_large = (!rgba.is_null()).then(|| scene.host.texture_extent_error(width, height)).flatten();
    let Some(player) = scene.host.player_mut(id) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let pack = match unsafe { optional_c_str(pack_name) } {
        Ok(pack) => pack,
        Err(msg) => return fail(SS_ERROR_INVALID_ARGUMENT, msg),
    };
    let Some(name) = (unsafe { c_str(cellmap_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "cellmap_name is null or not UTF-8") };

    // A live override is restorable even after a load dropped its pack.
    if !player.can_replace(pack, name) && !(rgba.is_null() && player.is_cellmap_overridden(pack, name)) {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("{name}: the pack is not registered, or names no cellmap or texture by that name"));
    }
    if rgba.is_null() {
        player.restore_cellmap_texture(pack, name);
        return SS_OK;
    }
    if let Some(why) = too_large {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("{name}: {why}"));
    }
    // Inside the device's limit, so the product cannot overflow.
    let len = (width as usize) * (height as usize) * 4;
    match player.set_cellmap_texture(pack, name, unsafe { std::slice::from_raw_parts(rgba, len) }, width, height) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("{name}: {e}")),
    }
}

/// Whether a cellmap currently carries a runtime override on this player.
/// `pack_name` null selects the main pack; a null/destroyed handle reads false.
///
/// # Safety
/// `pack_name` must be null or NUL-terminated UTF-8; `cellmap_name` must be
/// NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_cellmap_overridden(handle: *mut SsPlayer, pack_name: *const c_char, cellmap_name: *const c_char) -> bool {
    let Some(player) = (unsafe { player(handle) }) else { return false };
    let Ok(pack) = (unsafe { optional_c_str(pack_name) }) else { return false };
    let Some(name) = (unsafe { c_str(cellmap_name) }) else { return false };
    player.is_cellmap_overridden(pack, name)
}

/// How many cellmap and TextureChange-target names a pack offers for replacement.
/// `pack_name` null selects the main pack; 0 if nothing is loaded.
///
/// # Safety
/// `pack_name` must be null or a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cellmap_texture_count(handle: *mut SsPlayer, pack_name: *const c_char) -> u32 {
    let Some(player) = (unsafe { player(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return 0;
    };
    let pack = match unsafe { optional_c_str(pack_name) } {
        Ok(pack) => pack,
        Err(msg) => {
            set_last_error(msg);
            return 0;
        }
    };
    player.replaceable_cellmap_names(pack).map(|names| names.len() as u32).unwrap_or(0)
}

/// The `index`-th replaceable name of a pack — what to pass
/// `ss_player_set_cellmap_texture`. `pack_name` null selects the main pack.
///
/// The string is owned by the scene and stays valid until the next call to this
/// function on the same scene. Copy it if you need to keep it. Null if out of
/// range.
///
/// # Safety
/// `pack_name` must be null or a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cellmap_texture_name(handle: *mut SsPlayer, pack_name: *const c_char, index: u32) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let pack = match unsafe { optional_c_str(pack_name) } {
        Ok(pack) => pack,
        Err(msg) => {
            set_last_error(msg);
            return std::ptr::null();
        }
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.replaceable_cellmap_names(pack)).and_then(|names| names.into_iter().nth(index as usize)) else {
        set_last_error(format!("no replaceable texture at index {index}"));
        return std::ptr::null();
    };
    lend_name(&mut scene.texture_name_scratch, name, "texture name")
}

// The example below uses line comments: cbindgen renders these docs into a C
// block comment, which a `*/` would close early.
/// How many things the player's last load could not get.
///
/// `ss_player_load` reports an error only when the `.ssab` itself is unreadable —
/// one missing atlas must not cost you the character — so this is how a caller
/// tells a complete load from one that played anyway:
///
/// ```c
/// if (ss_player_load(player, path) != SS_OK) {
/// // the .ssab itself
/// } else if (ss_player_missing_count(player) > 0) {
/// // it plays, but something is a silhouette or absent
/// }
/// ```
///
/// Describes the most recent load, not the player's history. Zero for a null or
/// destroyed handle, which is indistinguishable from success — check the load's
/// own return value for that.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_missing_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.missing_assets().len() as u32).unwrap_or(0)
}

/// Detail of one entry in the list `ss_player_missing_count` sizes.
///
/// Writes `out` and returns `SS_OK`, or leaves it untouched and reports why.
///
/// # Safety
/// `out` must point at a writable `ss_missing_asset_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_missing_at(handle: *mut SsPlayer, index: u32, out: *mut SsMissingAsset) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };

    // Copied out before the scratch is touched: the borrow of the player ends
    // here, and `scene` is needed mutably to own the string handed back.
    let Some(missing) = scene.host.player_mut(id).and_then(|p| p.missing_assets().get(index as usize)).cloned() else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("nothing missing at index {index}"));
    };
    let kind = match missing.kind {
        MissingKind::Texture => SS_MISSING_TEXTURE,
        MissingKind::Pack => SS_MISSING_PACK,
    };
    let Ok(name) = CString::new(missing.name) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "name contains an interior NUL");
    };
    scene.missing_scratch = name;
    unsafe { out.write(SsMissingAsset { kind, slot: missing.slot, name: scene.missing_scratch.as_ptr() }) };
    SS_OK
}

// --- playback control -----------------------------------------------------

/// Select the animation to play, rebuilding the instance tree. It is left at its
/// start frame and not playing — call `ss_player_play` to start it.
///
/// This is where playback allocates (contexts, slots), so `ss_player_play` and
/// the other transport calls stay allocation-free.
///
/// # Safety
/// `anim_name` must be a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_animation(handle: *mut SsPlayer, anim_name: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(name) = (unsafe { c_str(anim_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "anim_name is null or not UTF-8") };
    match player.set_animation(name) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("{name}: {e}")),
    }
}

/// Start the selected animation from the head of its section, re-arming the loop
/// count. Not a resume: it rewinds, so lifting a `ss_player_pause` is
/// `ss_player_resume`'s job.
/// Does nothing until `ss_player_set_animation` has succeeded.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_play(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.play();
    }
}

/// `ss_player_play` from `start_frame` rather than the head of the section. The
/// family spells this `play(startFrame)`; C has no overloads, so it is a second
/// entry point here. Re-arms the loop count exactly as `ss_player_play` does. A
/// frame outside the section is brought inside it, as `ss_player_seek` does.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_play_from(handle: *mut SsPlayer, start_frame: f32) {
    if let Some(player) = unsafe { player(handle) } {
        player.play_from(start_frame);
    }
}

/// Hold playback on the current frame. Idempotent, and ignored while nothing is
/// playing. Lift it with `ss_player_resume`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_pause(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.pause();
    }
}

/// Lift a `ss_player_pause`, carrying on from the same frame. Idempotent, and a
/// no-op on a stopped animation — starting one is `ss_player_play`'s job.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_resume(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.resume();
    }
}

/// Stop playback. The playhead stays where it stands; nothing rewinds.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_stop(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.stop();
    }
}

/// Scale playback speed; 1.0 is the authored speed.
///
/// Zero and negative values **stop** the playhead where it stands. To play
/// backwards use `ss_player_set_playback_direction`, which is the separate
/// setting that controls direction.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_speed_scale(handle: *mut SsPlayer, speed: f32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_speed_scale(speed);
    }
}

/// The speed in effect, as a multiple of the frame rate: `0` for a speed that
/// was set to zero or below, since that is the stop it became.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_speed_scale(handle: *mut SsPlayer) -> f32 {
    unsafe { player(handle) }.map(|p| p.speed_scale()).unwrap_or(1.0)
}

/// Whether an animation has been started and has neither stopped nor finished.
/// `ss_player_pause` leaves it true; `ss_player_is_pausing` says whether it is
/// held.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_playing(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_playing()).unwrap_or(false)
}

/// Whether playback is held in place. `ss_player_is_playing` stays true.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_pausing(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_pausing()).unwrap_or(false)
}

/// Which way the playhead is actually travelling — not the heading
/// `ss_player_set_playback_direction` configured, which `ss_player_playback_direction`
/// reports. Under ping-pong the return leg runs backward while the configured
/// heading still reads forward. Gate audio on this: SpriteStudio has no reverse
/// audio. True with no animation set up.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_playing_forward(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_playing_forward()).unwrap_or(true)
}

/// Whether every configured loop has played. Sticky until the next play or
/// `ss_player_set_animation`, and never true under an infinite loop.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_finished(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_finished()).unwrap_or(false)
}

/// Whether the last `ss_scene_update` crossed a loop boundary. An edge: true
/// only inside the update that crossed.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_just_looped(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.just_looped()).unwrap_or(false)
}

/// Jump to `frame`. Fractional values are honoured.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_seek(handle: *mut SsPlayer, frame: f32) {
    if let Some(player) = unsafe { player(handle) } {
        player.seek(frame);
    }
}

/// Current playhead position, fractional. 0 when nothing is loaded.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_frame_no(handle: *mut SsPlayer) -> f32 {
    unsafe { player(handle) }.map(|p| p.frame_no()).unwrap_or(0.0)
}

/// First frame of the range being played; follows
/// `ss_player_set_animation_section`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_start_frame(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.start_frame()).unwrap_or(0)
}

/// Last frame of that range.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_end_frame(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.end_frame()).unwrap_or(0)
}

/// Length of that range, both ends inclusive.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_total_frames(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.total_frames()).unwrap_or(0)
}

/// `count` cycles then stop; `-1` (or `0`) loops forever. Under ping-pong one
/// cycle is a full round trip.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_loop_count(handle: *mut SsPlayer, count: i32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_loop_count(count);
    }
}

/// The configured loop count — before an animation is set up, the one
/// `ss_player_set_loop_count` is holding for it, or 0 when none was set.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_loop_count(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.loop_count()).unwrap_or(0)
}

/// How many cycles of the loop count are left; 0 with no animation.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_remaining_loops(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.remaining_loops()).unwrap_or(0)
}

/// Override the advance rate in fps. Prefer `ss_player_set_speed_scale`, which scales
/// playback without replacing the authored rate.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_frame_rate(handle: *mut SsPlayer, fps: i32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_frame_rate(fps);
    }
}

/// The rate the animation advances at. 0 when nothing is loaded.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_frame_rate(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.frame_rate()).unwrap_or(0)
}

/// Restrict playback to `start..=end` of the current animation, so looping and
/// ping-pong turn around inside that range. Both ends are included; an end
/// outside the animation (`-1`, say) stands for the animation's edge on that
/// side. An end before the start, both inside the animation, is refused with
/// the runtime's invalid-parameter code, and the section and the playhead stay
/// as they were.
///
/// Call it **after** `ss_player_set_animation`: frame numbers only mean
/// something inside the animation they were measured in, and setting an
/// animation rebuilds the tree and takes the section with it.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_animation_section(handle: *mut SsPlayer, start: i32, end: i32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.set_animation_section(start, end) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("section {start}..={end}: {e}")),
    }
}

/// `direction`: 0 forward, 1 backward. `style`: 0 normal, 1 ping-pong. Set as a
/// pair — pass the current value for whichever you are not changing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_playback_direction(handle: *mut SsPlayer, direction: i32, style: i32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_playback_direction(PlaybackDirection::from_wire(direction), PlaybackStyle::from_wire(style));
    }
}

/// 0 forward, 1 backward.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_playback_direction(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.playback_direction().as_wire()).unwrap_or(0)
}

/// 0 normal, 1 ping-pong.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_playback_style(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.playback_style().as_wire()).unwrap_or(0)
}

/// True (the default) draws between authored frames; false floors the frame that
/// is drawn, pinning playback to whole ones.
///
/// The playhead keeps its fraction either way — `ss_player_frame_no` reports it
/// unrounded — and so does the stepping of instance and effect children. This
/// affects only what is drawn.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_sub_frame_enabled(handle: *mut SsPlayer, enabled: bool) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_sub_frame_enabled(enabled);
    }
}

/// See `ss_player_set_sub_frame_enabled`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_sub_frame_enabled(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.sub_frame_enabled()).unwrap_or(true)
}

/// True (the default) keeps playback on the wall clock by dropping frames under
/// load; false never skips a frame, and falls behind the clock instead when
/// `ss_scene_update` calls cannot keep up.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_frame_skip_enabled(handle: *mut SsPlayer, skip: bool) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_frame_skip_enabled(skip);
    }
}

/// See `ss_player_set_frame_skip_enabled`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_frame_skip_enabled(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.frame_skip_enabled()).unwrap_or(true)
}

// --- Per-part overrides ---
//
// Indices address the root animation and are stable within one pack, so resolve
// a name once with `ss_player_find_part_index` and keep the index. Overrides do
// not reach inside an instance part — its child runs as its own context. Call
// them only after `ss_player_set_animation`, which sizes the runtime's override
// table and clears everything but a permanent override.

/// Resolve a part name to its index in the current animation, or -1 when the
/// name is unknown, `name` is not valid UTF-8, or no animation is set up.
///
/// Unlike the calls below this returns an index rather than a status, so it does
/// not touch `ss_last_error`.
///
/// # Safety
/// `handle` must be a live handle or null; `name` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_find_part_index(handle: *mut SsPlayer, name: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return -1 };
    let Some(name) = (unsafe { c_str(name) }) else { return -1 };
    player.find_part_index(name).map(|i| i as i32).unwrap_or(-1)
}

/// Force-hide a part (`hide` true) or revert it to the animation. `cascade`
/// propagates a force-hide to the part's descendants — a keyframe hide never
/// cascades, so this is the only way to hide a sub-tree.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_visibility_override_by_index(handle: *mut SsPlayer, part: u32, hide: bool, cascade: bool) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.set_part_visibility_override_by_index(part, hide, cascade) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

// --- overrides, by part name ------------------------------------------
//
// The unsuffixed form takes a NAME; `_by_index` is the optimisation for a caller
// that cached one. Each of these resolves
// the name and forwards to its sibling, so the two cannot drift apart, and an
// unknown name fails with SS_ERROR_INVALID_ARGUMENT rather than doing nothing.
//
// Written out rather than generated by a macro: cbindgen does not expand macros,
// and a C entry point that never reaches the header cannot be called.

/// Force-hide a part (`hide` true) or revert it to the animation, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_visibility_override(handle: *mut SsPlayer, part: *const c_char, hide: bool, cascade: bool) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_set_part_visibility_override_by_index(handle, index, hide, cascade) }
}

/// Revert a part to the animation's own visibility, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_visibility_override(handle: *mut SsPlayer, part: *const c_char) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_clear_part_visibility_override_by_index(handle, index) }
}

/// Override a part's colour, by part name. Arguments as the `_by_index` sibling.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_color_override(handle: *mut SsPlayer, part: *const c_char, rgba: u32, blend_op: u8, priority: u8) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_set_part_color_override_by_index(handle, index, rgba, blend_op, priority) }
}

/// Four-corner colour override, by part name. Arguments as the `_by_index` sibling.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_color_override_corners(handle: *mut SsPlayer, part: *const c_char, corners: *const u8, blend_op: u8, priority: u8) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_set_part_color_override_corners_by_index(handle, index, corners, blend_op, priority) }
}

/// Revert a part to the animation's own colour, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_color_override(handle: *mut SsPlayer, part: *const c_char) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_clear_part_color_override_by_index(handle, index) }
}

/// Make a part draw a different cell, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_cell_override(handle: *mut SsPlayer, part: *const c_char, cellmap_name: *const c_char, cell_name: *const c_char, priority: u8) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_set_part_cell_override_by_index(handle, index, cellmap_name, cell_name, priority) }
}

/// Revert a part to the animation's own cell, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_cell_override(handle: *mut SsPlayer, part: *const c_char) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_clear_part_cell_override_by_index(handle, index) }
}

/// Write a part's current-frame transform into `out`, by part name.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_part_transform(handle: *mut SsPlayer, part: *const c_char, out: *mut f32) -> i32 {
    let Some(name) = (unsafe { c_str(part) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "part name is null or not UTF-8");
    };
    let index = {
        let Some(player) = (unsafe { player(handle) }) else {
            return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
        };
        match player.find_part_index(name) {
            Some(i) => i,
            None => return fail(SS_ERROR_INVALID_ARGUMENT, format!("no part called '{name}'")),
        }
    };
    unsafe { ss_player_part_transform_by_index(handle, index, out) }
}

/// Revert a part to the animation's own visibility.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_visibility_override_by_index(handle: *mut SsPlayer, part: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.clear_part_visibility_override_by_index(part) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

/// Override a part's colour. `blend_op`: 0 mix, 1 mul, 2 add, 3 sub. `rgba` is
/// packed `0xRRGGBBAA` in the authored 8-bit sRGB space — do not pre-multiply
/// it. `priority`: 0 until the next keyframe, 1 until the next animation, 2
/// permanent. Normal parts only; other kinds ignore it and still return `SS_OK`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_color_override_by_index(handle: *mut SsPlayer, part: u32, rgba: u32, blend_op: u8, priority: u8) -> i32 {
    let Some(blend_op) = BlendOp::from_wire(blend_op) else { return fail(SS_ERROR_INVALID_ARGUMENT, "blend_op must be 0..=3") };
    let Some(priority) = OverridePriority::from_wire(priority) else { return fail(SS_ERROR_INVALID_ARGUMENT, "priority must be 0..=2") };
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.set_part_color_override_by_index(part, rgba, blend_op, priority) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

/// Four-corner colour override, for a gradient. `corners` points at 16 bytes in
/// the runtime's order — left-top, right-top, left-bottom, right-bottom, each
/// `[r, g, b, a]`. Otherwise as `ss_player_set_part_color_override`.
///
/// # Safety
/// `handle` must be a live handle or null; `corners` must point at 16 readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_color_override_corners_by_index(handle: *mut SsPlayer, part: u32, corners: *const u8, blend_op: u8, priority: u8) -> i32 {
    let Some(blend_op) = BlendOp::from_wire(blend_op) else { return fail(SS_ERROR_INVALID_ARGUMENT, "blend_op must be 0..=3") };
    let Some(priority) = OverridePriority::from_wire(priority) else { return fail(SS_ERROR_INVALID_ARGUMENT, "priority must be 0..=2") };
    if corners.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "corners is null");
    }
    let mut rgba = [[0u8; 4]; 4];
    let bytes = unsafe { std::slice::from_raw_parts(corners, 16) };
    for (corner, chunk) in rgba.iter_mut().zip(bytes.as_chunks::<4>().0) {
        corner.copy_from_slice(chunk);
    }
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.set_part_color_override_corners_by_index(part, rgba, blend_op, priority) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

/// Revert a part to the animation's own colour.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_color_override_by_index(handle: *mut SsPlayer, part: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.clear_part_color_override_by_index(part) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

/// Make a part draw a different cell. `cellmap_name` is written without the
/// `.ssce` extension. Normal and Mask parts only; fails when the cell cannot be
/// resolved against the loaded pack.
///
/// # Safety
/// `handle` must be a live handle or null; both names must be valid
/// null-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_part_cell_override_by_index(handle: *mut SsPlayer, part: u32, cellmap_name: *const c_char, cell_name: *const c_char, priority: u8) -> i32 {
    let Some(priority) = OverridePriority::from_wire(priority) else { return fail(SS_ERROR_INVALID_ARGUMENT, "priority must be 0..=2") };
    let Some(cellmap_name) = (unsafe { c_str(cellmap_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "cellmap_name is null or not UTF-8") };
    let Some(cell_name) = (unsafe { c_str(cell_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "cell_name is null or not UTF-8") };
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.set_part_cell_override_by_index(part, cellmap_name, cell_name, priority) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part} -> {cellmap_name}/{cell_name}: {e}")),
    }
}

/// Revert a part to the animation's own cell.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_part_cell_override_by_index(handle: *mut SsPlayer, part: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    match player.clear_part_cell_override_by_index(part) {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("part {part}: {e}")),
    }
}

/// Drop every override on the root animation at once.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_all_part_overrides(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.clear_all_part_overrides();
    }
}

/// How many parts the root animation has; 0 before one is set up.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_part_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.part_count() as u32).unwrap_or(0)
}

/// Whether `part` is a **skinned** mesh — a mesh part whose vertices are drawn
/// by bone skinning: `1` if it is, `0` if it is not (a rigid deform-only mesh,
/// or any non-mesh part — all good follow targets), or `-1` when the name is
/// unknown, `part` is not valid UTF-8, or no pack is bound.
///
/// A skinned mesh cannot be followed with `ss_player_part_transform`: its node
/// stays at the setup position (near the character root) while the bones move
/// the visible vertices, so a follower snaps to the root rather than onto the
/// art. Use this to warn in a "follow this part" picker, or to steer the choice
/// to a null / bone part, which carries its transform. Like
/// `ss_player_find_part_index` this returns a value rather than a status, so it
/// does not touch `ss_last_error`.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_part_skinned_mesh(handle: *mut SsPlayer, part: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return -1 };
    let Some(part) = (unsafe { c_str(part) }) else { return -1 };
    match player.is_part_skinned_mesh(part) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

/// Index form of `ss_player_is_part_skinned_mesh`: `1` skinned, `0` not, `-1`
/// when `part` is out of range or no pack is bound.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_part_skinned_mesh_by_index(handle: *mut SsPlayer, part: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return -1 };
    match player.is_part_skinned_mesh_by_index(part) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

/// Whether `part` is hidden on the frame the last `ss_scene_update` built: `1`
/// hidden, `0` shown or no frame built yet, or `-1` when the name is unknown,
/// `part` is not valid UTF-8, or no animation is set up. An override shows from
/// the next update.
///
/// The companion to `ss_player_part_transform`, which reports where a part
/// *would* be whether or not it is drawn: a host following a part needs both.
/// Like `ss_player_is_part_skinned_mesh` it returns a value rather than a
/// status, so it does not touch `ss_last_error`.
///
/// # Safety
/// `handle` must be a live handle or null; `part` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_part_hidden(handle: *mut SsPlayer, part: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return -1 };
    let Some(part) = (unsafe { c_str(part) }) else { return -1 };
    match player.is_part_hidden(part) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

/// Index form of `ss_player_is_part_hidden`: `1` hidden, `0` shown, `-1` when
/// `part` is out of range or no animation is set up.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_part_hidden_by_index(handle: *mut SsPlayer, part: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return -1 };
    match player.is_part_hidden_by_index(part) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

// --- Motion blending: tracks and sources ---
//
// The track stack over `SSPlayer`'s track API: tracks fold onto the setup pose
// in ascending order, track 0 being what `ss_player_set_animation` establishes.
// A track's alpha is its strength; a source's weight only sets proportions
// among the animations sharing one track.
//
// Reads follow this face's convention rather than the SDK C-API's NaN: a read
// of a track or source that does not exist answers 0, so check
// `ss_player_track_count` first. Two reads cannot use 0 and say so:
// `ss_player_track_fade_progress` (-1 when not fading, since 0 is a fade just
// started) and `ss_player_track_main_source` (`SS_INVALID_SOURCE`, since 0 is a
// handle).

/// `ss_player_set_track_blend`: lerp toward the track's pose.
pub const SS_TRACK_BLEND_MIX: u32 = 0;
/// `ss_player_set_track_blend`: add the track's offset from the setup pose.
pub const SS_TRACK_BLEND_ADDITIVE: u32 = 1;
/// `ss_player_set_track_sync`: an animation laid on the track starts from its head.
pub const SS_TRACK_SYNC_FREE: u32 = 0;
/// `ss_player_set_track_sync`: it starts at the phase track 0 stands at.
pub const SS_TRACK_SYNC_START: u32 = 1;
/// `ss_player_track_main_source` on a track with no animation.
pub const SS_INVALID_SOURCE: u32 = u32::MAX;

/// Map a track or source call onto the status convention.
fn track_status(result: Result<(), crate::SSRuntimeError>, what: std::fmt::Arguments<'_>) -> i32 {
    match result {
        Ok(()) => SS_OK,
        Err(e) => fail(e.as_code(), format!("{what}: {e}")),
    }
}

/// Put `anim_name` on `track`, replacing what it was playing. Track 0 is better
/// set with `ss_player_set_animation`, which rebuilds the instance tree; this is
/// for the overlay tracks above it. On track 0 it still makes `anim_name` the
/// current animation.
///
/// # Safety
/// `handle` must be a live handle or null; `anim_name` a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_animation(handle: *mut SsPlayer, track: u32, anim_name: *const c_char) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(name) = (unsafe { c_str(anim_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "anim_name is null or not UTF-8") };
    track_status(player.set_track_animation(track, name), format_args!("track {track}, {name}"))
}

/// Number of tracks, empty ones included; 0 before an animation is set up.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.track_count()).unwrap_or(0)
}

/// Silence a track. Track 0 is refused — fade it to alpha 0 instead.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_clear_track(handle: *mut SsPlayer, track: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.clear_track(track), format_args!("track {track}"))
}

/// How much of `track` survives onto the pose the tracks below produced. Not
/// clamped: above 1 extrapolates, 0 or below contributes nothing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_alpha(handle: *mut SsPlayer, track: u32, alpha: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_alpha(track, alpha), format_args!("track {track}"))
}

/// `track`'s alpha; 0 for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_alpha(handle: *mut SsPlayer, track: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.track_alpha(track)).unwrap_or(0.0)
}

/// `blend` is one of `SS_TRACK_BLEND_*`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_blend(handle: *mut SsPlayer, track: u32, blend: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let blend = match blend {
        SS_TRACK_BLEND_MIX => crate::TrackBlend::Mix,
        SS_TRACK_BLEND_ADDITIVE => crate::TrackBlend::Additive,
        _ => return fail(SS_ERROR_INVALID_ARGUMENT, format!("blend {blend} is not one of SS_TRACK_BLEND_*")),
    };
    track_status(player.set_track_blend(track, blend), format_args!("track {track}"))
}

/// One of `SS_TRACK_BLEND_*`; `SS_TRACK_BLEND_MIX` for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_blend(handle: *mut SsPlayer, track: u32) -> u32 {
    match unsafe { player(handle) }.and_then(|p| p.track_blend(track)) {
        Some(crate::TrackBlend::Additive) => SS_TRACK_BLEND_ADDITIVE,
        _ => SS_TRACK_BLEND_MIX,
    }
}

/// `sync` is one of `SS_TRACK_SYNC_*`: where the animations laid on `track` from
/// now on start. Set it before laying; a track with nothing on it yet is created
/// for it, and `ss_player_set_animation` resets every track to `FREE`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_sync(handle: *mut SsPlayer, track: u32, sync: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let sync = match sync {
        SS_TRACK_SYNC_FREE => crate::TrackSync::Free,
        SS_TRACK_SYNC_START => crate::TrackSync::Start,
        _ => return fail(SS_ERROR_INVALID_ARGUMENT, format!("sync {sync} is not one of SS_TRACK_SYNC_*")),
    };
    track_status(player.set_track_sync(track, sync), format_args!("track {track}"))
}

/// One of `SS_TRACK_SYNC_*`; `SS_TRACK_SYNC_FREE` for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_sync(handle: *mut SsPlayer, track: u32) -> u32 {
    match unsafe { player(handle) }.and_then(|p| p.track_sync(track)) {
        Some(crate::TrackSync::Start) => SS_TRACK_SYNC_START,
        _ => SS_TRACK_SYNC_FREE,
    }
}

/// Fade `track` to `anim_name` over `duration_ms`, starting from whatever it is
/// playing. Advanced by `ss_scene_update`. On track 0, `anim_name` takes over
/// from the call on: it is the current animation, its state is what
/// `ss_player_is_finished` reports, and it plays with the speed, direction and
/// loop count the host set. The instance tree is not rebuilt; the instance and
/// effect parts belong to the pack, so the running children carry on.
///
/// # Safety
/// `handle` must be a live handle or null; `anim_name` a NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_crossfade(handle: *mut SsPlayer, track: u32, anim_name: *const c_char, duration_ms: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(name) = (unsafe { c_str(anim_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "anim_name is null or not UTF-8") };
    track_status(player.crossfade(track, name, duration_ms), format_args!("track {track}, {name}"))
}

/// Drive `track`'s alpha to `target` over `duration_ms`. Fading track 0 to 0
/// settles the character onto the setup pose.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_fade_track(handle: *mut SsPlayer, track: u32, target: f32, duration_ms: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.fade_track(track, target, duration_ms), format_args!("track {track}"))
}

/// How far the fade on `track` has got, 0 to 1; **-1** when it is not fading,
/// since 0 is a fade that has just started.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_fade_progress(handle: *mut SsPlayer, track: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.track_fade_progress(track)).unwrap_or(-1.0)
}

/// Stop the fade on `track`, leaving alpha and weights where they stand.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cancel_track_fade(handle: *mut SsPlayer, track: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.cancel_track_fade(track), format_args!("track {track}"))
}

/// Seek `track`'s animation — how a continuous-control axis is driven.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_frame(handle: *mut SsPlayer, track: u32, frame: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_frame(track, frame), format_args!("track {track}"))
}

/// `track`'s playhead; 0 for a track with no animation.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_frame(handle: *mut SsPlayer, track: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.track_frame(track)).unwrap_or(0.0)
}

/// `track`'s own playback speed; 0 parks it, which is how a scrubbed axis stays
/// where `ss_player_set_track_frame` puts it.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_speed(handle: *mut SsPlayer, track: u32, speed: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_speed(track, speed), format_args!("track {track}"))
}

// A track's playback settings are the track's, not its animation's: they reach
// every animation on it now, both sides of a crossfade included, and every one
// laid on it later. Track 0's are the transport calls above
// (`ss_player_set_speed_scale` and the rest). The loop count is the exception:
// it belongs to the animation, and laying another one starts it looping
// forever again.

/// What `ss_player_set_track_speed` stored; 0 for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_speed(handle: *mut SsPlayer, track: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.track_speed(track)).unwrap_or(0.0)
}

/// `ss_player_set_frame_rate` for one track.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_frame_rate(handle: *mut SsPlayer, track: u32, fps: i32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_frame_rate(track, fps), format_args!("track {track}"))
}

/// The rate `track`'s animation plays at, the override or the authored rate; 0
/// for a track with neither, or that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_frame_rate(handle: *mut SsPlayer, track: u32) -> i32 {
    unsafe { player(handle) }.and_then(|p| p.track_frame_rate(track)).unwrap_or(0)
}

/// `ss_player_set_frame_skip_enabled` for one track.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_frame_skip_enabled(handle: *mut SsPlayer, track: u32, skip: bool) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_frame_skip_enabled(track, skip), format_args!("track {track}"))
}

/// `false` for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_frame_skip_enabled(handle: *mut SsPlayer, track: u32) -> bool {
    unsafe { player(handle) }.and_then(|p| p.track_frame_skip_enabled(track)).unwrap_or(false)
}

/// `ss_player_set_playback_direction` for one track: `direction` and `style`
/// take the same `0` / `1` values.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_playback_direction(handle: *mut SsPlayer, track: u32, direction: i32, style: i32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_playback_direction(track, PlaybackDirection::from_wire(direction), PlaybackStyle::from_wire(style)), format_args!("track {track}"))
}

/// `0` forward, `1` backward; 0 for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_playback_direction(handle: *mut SsPlayer, track: u32) -> i32 {
    unsafe { player(handle) }.and_then(|p| p.track_playback_direction(track)).map(PlaybackDirection::as_wire).unwrap_or(0)
}

/// `0` normal, `1` ping-pong; 0 for a track that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_playback_style(handle: *mut SsPlayer, track: u32) -> i32 {
    unsafe { player(handle) }.and_then(|p| p.track_playback_style(track)).map(PlaybackStyle::as_wire).unwrap_or(0)
}

/// How many times `track`'s animation plays before it holds its last frame;
/// `-1` (or `0`) loops forever. Set it after laying the animation: one is laid
/// looping forever. On track 0 this is `ss_player_set_loop_count`, and the
/// player keeps the count for every animation laid there.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_loop_count(handle: *mut SsPlayer, track: u32, count: i32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_loop_count(track, count), format_args!("track {track}"))
}

/// `-1` for a track that loops forever; 0 for one with no animation, a count
/// no animation reads back as.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_loop_count(handle: *mut SsPlayer, track: u32) -> i32 {
    unsafe { player(handle) }.and_then(|p| p.track_loop_count(track)).unwrap_or(0)
}

/// Whether `track`'s animation has played its loop count out and holds its last
/// frame. A state, as `ss_player_is_finished` is for track 0; there is no edge.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_track_finished(handle: *mut SsPlayer, track: u32) -> bool {
    unsafe { player(handle) }.is_some_and(|p| p.is_track_finished(track))
}

/// Whether the last `ss_scene_update` wrapped `track`'s animation back to its
/// start, as `ss_player_just_looped` is for track 0.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_just_looped(handle: *mut SsPlayer, track: u32) -> bool {
    unsafe { player(handle) }.is_some_and(|p| p.track_just_looped(track))
}

/// How far into a crossfade on `track` the outgoing animation keeps firing
/// events: while its share of the track, `1 - progress`, is at least
/// `threshold`. The default, infinity, silences it from the moment the fade
/// begins; `0.5` keeps it firing for the first half. Kept by the track. The
/// update that completes the fade has already released the outgoing animation,
/// so it fires nothing there, even at 0.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_track_outgoing_event_threshold(handle: *mut SsPlayer, track: u32, threshold: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_track_outgoing_event_threshold(track, threshold), format_args!("track {track}"))
}

/// The track's outgoing event threshold (infinity by default); 0 for a track
/// that does not exist.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_outgoing_event_threshold(handle: *mut SsPlayer, track: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.track_outgoing_event_threshold(track)).unwrap_or(0.0)
}

/// The source carrying `track`'s animation; `SS_INVALID_SOURCE` when the track
/// has none, since 0 is a handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_track_main_source(handle: *mut SsPlayer, track: u32) -> u32 {
    unsafe { player(handle) }.and_then(|p| p.track_main_source(track)).unwrap_or(SS_INVALID_SOURCE)
}

/// Lay `anim_name` on `track` beside what it already carries, at `weight`, and
/// write its handle to `out_source`. On an empty track it becomes the main
/// source. `out_source` is untouched on failure.
///
/// # Safety
/// `handle` must be a live handle or null; `anim_name` a NUL-terminated UTF-8
/// string; `out_source` a writable `uint32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_add_track_source(handle: *mut SsPlayer, track: u32, anim_name: *const c_char, weight: f32, out_source: *mut u32) -> i32 {
    if out_source.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out_source is null");
    }
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(name) = (unsafe { c_str(anim_name) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "anim_name is null or not UTF-8") };
    match player.add_track_source(track, name, weight) {
        Ok(source) => {
            unsafe { *out_source = source };
            SS_OK
        }
        Err(e) => fail(e.as_code(), format!("track {track}, {name}: {e}")),
    }
}

/// A source's share **within its track**; weights are ratios.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_source_weight(handle: *mut SsPlayer, source: u32, weight: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_source_weight(source, weight), format_args!("source {source}"))
}

/// A source's weight; 0 for a handle that names nothing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_source_weight(handle: *mut SsPlayer, source: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.source_weight(source)).unwrap_or(0.0)
}

/// Seek one source — how a host keeps sources of different lengths in step.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_source_frame(handle: *mut SsPlayer, source: u32, frame: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_source_frame(source, frame), format_args!("source {source}"))
}

/// A source's playhead; 0 for a handle that names nothing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_source_frame(handle: *mut SsPlayer, source: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.source_frame(source)).unwrap_or(0.0)
}

/// The weight at or above which `source` fires its events. Only track 0's main
/// source fires by default (the default threshold is infinity); lower this to
/// the source's weight or below to have it fire too.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_source_event_threshold(handle: *mut SsPlayer, source: u32, threshold: f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    track_status(player.set_source_event_threshold(source, threshold), format_args!("source {source}"))
}

/// A source's event threshold (infinity by default); 0 for a handle that names
/// nothing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_source_event_threshold(handle: *mut SsPlayer, source: u32) -> f32 {
    unsafe { player(handle) }.and_then(|p| p.source_event_threshold(source)).unwrap_or(0.0)
}

// --- Events ---
//
// Polled after `ss_scene_update`, which is what advanced the clock. Everything
// below describes that tick and is replaced by the next one, so a host that
// wants to keep a payload copies it before updating again.
//
// Each string a reader below returns stays valid until that reader's next call,
// as its own doc says.

/// Whether the last `ss_scene_update` was the first to run after an
/// `ss_player_play` / `ss_player_play_from`: true for exactly one update. Not
/// raised by `ss_player_resume`, which carries on rather than starting.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_just_started(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.just_started()).unwrap_or(false)
}

/// Whether the last `ss_scene_update` **completed** playback: true for exactly
/// one update, unlike the sticky `ss_player_is_finished`. Never true under an
/// infinite loop, and not raised by `ss_player_stop`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_just_finished(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.just_finished()).unwrap_or(false)
}

/// How many timeline events the last `ss_scene_update` crossed.
///
/// **Frames skipped over are included**: a long tick reports every frame it
/// stepped through, not just the one it landed on.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_event_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.events().len() as u32).unwrap_or(0)
}

/// Fill `out` with the `index`-th event of the last update.
///
/// Read `kind` first: it says which of the payload fields carry anything.
///
/// Returns `SS_OK`, or `SS_ERROR_INVALID_ARGUMENT` when the handle or `out` is
/// null or `index` is out of range, leaving `out` untouched.
///
/// # Safety
/// `handle` must be a live handle or null; `out` must point at a writable
/// `ss_event_data_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_event_at(handle: *mut SsPlayer, index: u32, out: *mut SsEventData) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    // Split into the two fields this needs rather than borrowing the scene whole:
    // the event is read straight out of the player and the string is copied into
    // the scratch beside it, so nothing is cloned to end a borrow. Cloning the
    // event to get there duplicated every string it carried — and a signal's
    // whole parameter list — once per event per frame.
    let SsScene { host, event_text_scratch, .. } = scene;
    let Some(event) = host.player_mut(id).and_then(|p| p.events().get(index as usize)) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("event {index} is out of range"));
    };

    let mut data = SsEventData {
        kind: 0,
        part_index: event.part_index(),
        frame_no: event.frame_no(),
        source: event.source(),
        has_integer: false,
        has_rect: false,
        has_point: false,
        has_text: false,
        integer: 0,
        rect: [0.0; 4],
        point: [0.0; 2],
        text: std::ptr::null(),
        param_count: 0,
        sound_list_name_hash: 0,
        sound_name_hash: 0,
        loop_num: 0,
    };
    let text: &str = match event {
        SsEvent::UserData(u) => {
            data.kind = SS_EVENT_USER_DATA;
            data.has_integer = u.integer.is_some();
            data.has_rect = u.rect.is_some();
            data.has_point = u.point.is_some();
            data.has_text = u.text.is_some();
            data.integer = u.integer.unwrap_or(0);
            data.rect = u.rect.unwrap_or([0.0; 4]);
            data.point = u.point.unwrap_or([0.0; 2]);
            u.text.as_deref().unwrap_or_default()
        }
        SsEvent::Signal(sig) => {
            data.kind = SS_EVENT_SIGNAL;
            data.param_count = sig.params.len() as u32;
            &sig.command_id
        }
        SsEvent::Audio(a) => {
            data.kind = SS_EVENT_AUDIO;
            data.sound_list_name_hash = a.sound_list_name_hash;
            data.sound_name_hash = a.sound_name_hash;
            data.loop_num = a.loop_num;
            &a.sound_name
        }
    };

    data.text = event_text_scratch.set(text);
    unsafe { out.write(data) };
    SS_OK
}

/// How many parameters the `index`-th event carries, or 0 when it is not a
/// signal.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_event_signal_param_count(handle: *mut SsPlayer, index: u32) -> u32 {
    let Some(player) = (unsafe { player(handle) }) else { return 0 };
    match player.events().get(index as usize) {
        Some(SsEvent::Signal(s)) => s.params.len() as u32,
        _ => 0,
    }
}

/// Fill `out` with parameter `param` of the `index`-th event, which must be a
/// signal.
///
/// Returns `SS_OK`, or `SS_ERROR_INVALID_ARGUMENT` when either index is out of
/// range or the event is not a signal, leaving `out` untouched.
///
/// # Safety
/// `handle` must be a live handle or null; `out` must point at a writable
/// `ss_signal_param_data_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_event_signal_param_at(handle: *mut SsPlayer, index: u32, param: u32, out: *mut SsSignalParamData) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    // Two scratch slots and the host, borrowed apart — see `ss_player_event_at`.
    let SsScene { host, param_id_scratch, param_text_scratch, .. } = scene;
    let found = host.player_mut(id).and_then(|p| match p.events().get(index as usize) {
        Some(SsEvent::Signal(s)) => s.params.get(param as usize),
        _ => None,
    });
    let Some(p) = found else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("event {index} parameter {param} is out of range, or the event is not a signal"));
    };

    let mut data = SsSignalParamData { id: std::ptr::null(), value_type: SS_SIGNAL_VALUE_NONE, bool_value: false, int_value: 0, float_value: 0.0, text: std::ptr::null() };
    let mut text = "";
    match &p.value {
        SignalValue::Bool(b) => {
            data.value_type = SS_SIGNAL_VALUE_BOOL;
            data.bool_value = *b;
        }
        SignalValue::Index(i) => {
            data.value_type = SS_SIGNAL_VALUE_INDEX;
            data.int_value = *i;
        }
        SignalValue::Integer(i) => {
            data.value_type = SS_SIGNAL_VALUE_INTEGER;
            data.int_value = *i;
        }
        SignalValue::Floating(f) => {
            data.value_type = SS_SIGNAL_VALUE_FLOATING;
            data.float_value = *f;
        }
        SignalValue::Text(t) => {
            data.value_type = SS_SIGNAL_VALUE_TEXT;
            text = t;
        }
        SignalValue::None => {}
    }

    data.id = param_id_scratch.set(&p.id);
    data.text = param_text_scratch.set(text);
    unsafe { out.write(data) };
    SS_OK
}

/// Write the part's current-frame transform into `out` as the 2D affine
/// `[m00, m01, m10, m11, tx, ty]`, in animation-local (Y-down) space with
/// neither `ss_player_set_transform` nor the scene's projection applied. A point
/// maps as `x' = m00*x + m01*y + tx`, `y' = m10*x + m11*y + ty`.
///
/// Returns `SS_OK`, or `SS_ERROR_INVALID_ARGUMENT` when the handle or `out` is
/// null, no animation is set up, or `part` is out of range — `out` is untouched
/// in that case.
///
/// Call it after `ss_scene_update`: it describes the frame that produced. The
/// matrix exists for every part whether or not it is hidden, so a hidden part
/// still reports where it would have been.
///
/// # Safety
/// `handle` must be a live handle or null; `out` must point at 6 writable
/// `float`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_part_transform_by_index(handle: *mut SsPlayer, part: u32, out: *mut f32) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some(m) = player.part_transform_by_index(part) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("part {part} is out of range, or no animation is set up"));
    };
    unsafe { std::ptr::copy_nonoverlapping(m.as_ptr(), out, 6) };
    SS_OK
}

/// How many animations the main pack holds (0 if nothing is loaded).
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_animation_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.and_then(|p| p.animation_names()).map(|names| names.len() as u32).unwrap_or(0)
}

/// The `index`-th animation name of the main pack, or null if out of range.
///
/// The string is owned by the scene and stays valid until the next call to this
/// function on the same scene. Copy it if you need to keep it.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_animation_name(handle: *mut SsPlayer, index: u32) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.animation_names()).and_then(|names| names.into_iter().nth(index as usize)) else {
        set_last_error(format!("no animation at index {index}"));
        return std::ptr::null();
    };
    lend_name(&mut scene.name_scratch, name, "animation name")
}

/// Hand `name` to C through `scratch`, which owns it until the next call that
/// refills the same buffer. Null, with `ss_last_error` set, when the name holds
/// an interior NUL — no C string can carry one.
fn lend_name(scratch: &mut CString, name: String, what: &str) -> *const c_char {
    match CString::new(name) {
        Ok(name) => {
            *scratch = name;
            scratch.as_ptr()
        }
        Err(_) => {
            set_last_error(format!("{what} contains an interior NUL"));
            std::ptr::null()
        }
    }
}

/// The animation currently set up, or null before the first
/// `ss_player_set_animation` and again after a load replaced the pack. No
/// animation is not a failure, so that null leaves `ss_last_error` alone.
///
/// The string stays valid until the next call to this function on the same
/// scene. Copy it if you need to keep it.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_current_animation(handle: *mut SsPlayer) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.current_animation().map(str::to_owned)) else {
        return std::ptr::null();
    };
    lend_name(&mut scene.current_scratch, name, "animation name")
}

/// The name of part `index`, in part-index order — what turns the `part_index`
/// an event carries back into something a human reads. An unnamed part reads
/// as an empty string; null past the last part or with no pack bound.
///
/// Readable as soon as a pack is bound, while `ss_player_part_count` reads 0
/// until an animation is set up: walk it until it returns null. The string
/// stays valid until the next call to this function on the same scene.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_part_name(handle: *mut SsPlayer, index: u32) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.part_names()).and_then(|names| names.into_iter().nth(index as usize)) else {
        set_last_error(format!("no part at index {index}"));
        return std::ptr::null();
    };
    lend_name(&mut scene.part_name_scratch, name, "part name")
}

/// How many cellmaps the main pack holds (0 if nothing is loaded).
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cellmap_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.and_then(|p| p.cellmap_names()).map(|names| names.len() as u32).unwrap_or(0)
}

/// The `index`-th cellmap name of the main pack, without the `.ssce`
/// extension — the namespace `ss_player_set_part_cell_override` takes. Null if
/// out of range.
///
/// The string stays valid until the next call to this function on the same
/// scene, so it can be handed straight to `ss_player_cell_name`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cellmap_name(handle: *mut SsPlayer, index: u32) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.cellmap_names()).and_then(|names| names.into_iter().nth(index as usize)) else {
        set_last_error(format!("no cellmap at index {index}"));
        return std::ptr::null();
    };
    lend_name(&mut scene.cellmap_name_scratch, name, "cellmap name")
}

/// How many cells `cellmap` holds: 0 when no pack is bound, the cellmap is not
/// in it, or `cellmap` is not valid UTF-8.
///
/// # Safety
/// `handle` must be a live handle or null; `cellmap` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cell_count(handle: *mut SsPlayer, cellmap: *const c_char) -> u32 {
    let Some(player) = (unsafe { player(handle) }) else { return 0 };
    let Some(cellmap) = (unsafe { c_str(cellmap) }) else { return 0 };
    player.cell_names(cellmap).map(|names| names.len() as u32).unwrap_or(0)
}

/// The `index`-th cell name inside `cellmap` — the other half of what
/// `ss_player_set_part_cell_override` takes. Null if out of range, or when the
/// cellmap is not in the main pack.
///
/// The string stays valid until the next call to this function on the same
/// scene. Copy it if you need to keep it.
///
/// # Safety
/// `handle` must be a live handle or null; `cellmap` must be a valid
/// null-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_cell_name(handle: *mut SsPlayer, cellmap: *const c_char, index: u32) -> *const c_char {
    let Some((scene, id)) = (unsafe { scene_of(handle) }) else {
        set_last_error("player handle is null or destroyed");
        return std::ptr::null();
    };
    let Some(cellmap) = (unsafe { c_str(cellmap) }) else {
        set_last_error("cellmap is null or not valid UTF-8");
        return std::ptr::null();
    };
    let Some(name) = scene.host.player_mut(id).and_then(|p| p.cell_names(cellmap)).and_then(|names| names.into_iter().nth(index as usize)) else {
        set_last_error(format!("no cell at index {index} in cellmap {cellmap:?}"));
        return std::ptr::null();
    };
    lend_name(&mut scene.cell_name_scratch, name, "cell name")
}

// --- placement ------------------------------------------------

/// Place this player in its scene: translation in pixels from the centre, scale,
/// then rotation in radians.
///
/// `y` is measured **downward** from the centre, matching the Y-down space the
/// players and `ss_player_part_transform` live in.
///
/// Without this every player sits at the origin, on top of the others.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_transform(handle: *mut SsPlayer, x: f32, y: f32, scale_x: f32, scale_y: f32, rotation: f32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_transform(x, y, scale_x, scale_y, rotation);
    }
}

/// Back to the identity placement: centred, unscaled, unrotated.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_reset_transform(handle: *mut SsPlayer) {
    if let Some(player) = unsafe { player(handle) } {
        player.reset_transform();
    }
}

/// Fill `out` with the default placement: contain, centred, unscaled,
/// unflipped, unrotated, and the animation's own canvas as the box.
///
/// Start every `ss_placement_t` here. A zeroed struct asks for `scale = 0`, which
/// is a placement that draws nothing.
///
/// # Safety
/// `out` must point at a writable `ss_placement_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_placement_default(out: *mut SsPlacement) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let default = Placement::default();
    unsafe {
        out.write(SsPlacement {
            fit: SS_FIT_CONTAIN,
            align: SS_ALIGN_CENTER,
            frame: SsRect::default(),
            has_frame: false,
            offset_x: default.offset.0,
            offset_y: default.offset.1,
            scale: default.scale,
            flip_x: default.flip_x,
            flip_y: default.flip_y,
            rotation: default.rotation,
        })
    };
    SS_OK
}

/// Write the authored canvas of the animation now playing into `out`, as a box
/// in player-local units — what `ss_player_fit_into` fits when `has_frame` is
/// false.
///
/// Returns `SS_OK`, or `SS_ERROR_INVALID_ARGUMENT` when the handle or `out` is
/// null or no animation is set up — `out` is untouched in that case.
///
/// The box is the frame the artist composed in, placed against the origin by the
/// animation's pivot, not a measured bounding box: it costs nothing to read and
/// does not change when the animation does.
///
/// # Safety
/// `handle` must be a live handle or null; `out` must point at a writable
/// `ss_rect_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_canvas_rect(handle: *mut SsPlayer, out: *mut SsRect) -> i32 {
    if out.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "out is null");
    }
    let Some(player) = (unsafe { player(handle) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
    };
    let Some(rect) = player.canvas_rect() else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "no animation is set up");
    };
    unsafe { out.write(SsRect { x: rect.x, y: rect.y, width: rect.width, height: rect.height }) };
    SS_OK
}

/// Fit the animation into a `width` x `height` box and place it there, as
/// `ss_player_set_transform` would.
///
/// `out` may be null; when it is not, it receives the transform that was
/// written, so a host can read back the scale it got.
///
/// Returns `SS_OK`, or `SS_ERROR_INVALID_ARGUMENT` when the handle or
/// `placement` is null or `fit` / `align` is not one of the constants. A
/// collapsed box and an animation that is not set up are **not** errors: both
/// place the player centred and unscaled, which is what a host laying out a box
/// that has not been measured yet should get.
///
/// The size is in pixels of the render target, so call this again when that box
/// changes — on a resize, and after `ss_player_set_animation` when the canvas
/// differs.
///
/// # Safety
/// `handle` must be a live handle or null; `placement` must point at a readable
/// `ss_placement_t`; `out` must be null or point at a writable `ss_placed_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_fit_into(handle: *mut SsPlayer, width: f32, height: f32, placement: *const SsPlacement, out: *mut SsPlaced) -> i32 {
    if placement.is_null() {
        return fail(SS_ERROR_INVALID_ARGUMENT, "placement is null");
    }
    let desc = unsafe { *placement };
    let Some(fit) = fit_from_wire(desc.fit) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("fit {} is not an SS_FIT_* value", desc.fit));
    };
    let Some(align) = align_from_wire(desc.align) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("align {} is not an SS_ALIGN_* value", desc.align));
    };
    let Some(player) = (unsafe { player(handle) }) else {
        return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed");
    };
    let frame = desc.has_frame.then_some(Rect { x: desc.frame.x, y: desc.frame.y, width: desc.frame.width, height: desc.frame.height });
    let placed = player.fit_into(width, height, &Placement { fit, align, frame, offset: (desc.offset_x, desc.offset_y), scale: desc.scale, flip_x: desc.flip_x, flip_y: desc.flip_y, rotation: desc.rotation });
    if !out.is_null() {
        unsafe { out.write(SsPlaced { x: placed.x, y: placed.y, scale_x: placed.scale_x, scale_y: placed.scale_y }) };
    }
    SS_OK
}

/// `SS_FIT_*` to the Rust enum. `None` for anything else, which the caller turns
/// into `SS_ERROR_INVALID_ARGUMENT` rather than guessing at a default.
fn fit_from_wire(fit: u32) -> Option<Fit> {
    match fit {
        SS_FIT_CONTAIN => Some(Fit::Contain),
        SS_FIT_COVER => Some(Fit::Cover),
        SS_FIT_NONE => Some(Fit::None),
        _ => None,
    }
}

/// `SS_ALIGN_*` to the Rust enum. See [`fit_from_wire`] on the `None`.
fn align_from_wire(align: u32) -> Option<Align> {
    match align {
        SS_ALIGN_CENTER => Some(Align::Center),
        SS_ALIGN_TOP => Some(Align::Top),
        SS_ALIGN_BOTTOM => Some(Align::Bottom),
        SS_ALIGN_LEFT => Some(Align::Left),
        SS_ALIGN_RIGHT => Some(Align::Right),
        SS_ALIGN_TOP_LEFT => Some(Align::TopLeft),
        SS_ALIGN_TOP_RIGHT => Some(Align::TopRight),
        SS_ALIGN_BOTTOM_LEFT => Some(Align::BottomLeft),
        SS_ALIGN_BOTTOM_RIGHT => Some(Align::BottomRight),
        _ => None,
    }
}

/// Draw order within the scene; lower draws first. The order among equal values
/// is not guaranteed, so give players that overlap distinct orders.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_order(handle: *mut SsPlayer, order: i32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_order(order);
    }
}

/// The draw order `ss_player_set_order` set; `0` for a null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_order(handle: *mut SsPlayer) -> i32 {
    unsafe { player(handle) }.map(|p| p.order()).unwrap_or(0)
}

/// Draw nothing when `false`, while the timeline keeps running: the playhead
/// advances and events are reported, so hiding a character for a moment does not
/// slow it down. Use `ss_player_set_culled` to stop paying for a player that
/// cannot be seen at all.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_visible(handle: *mut SsPlayer, visible: bool) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_visible(visible);
    }
}

/// Whether the player draws, as `ss_player_set_visible` set it; `true` for a
/// null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_visible(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_visible()).unwrap_or(true)
}

/// Skip this player entirely when `true`: its timeline does not advance and it
/// produces no geometry, and the time spent culled is dropped. For a player the
/// caller knows cannot be seen; use `ss_player_set_visible(false)` to hide one
/// that should keep playing.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_culled(handle: *mut SsPlayer, culled: bool) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_culled(culled);
    }
}

/// Whether the player is culled, as `ss_player_set_culled` set it; `false` for a
/// null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_is_culled(handle: *mut SsPlayer) -> bool {
    unsafe { player(handle) }.map(|p| p.is_culled()).unwrap_or(false)
}

/// Player-level fade, clamped to 0..1. Mask coverage is unaffected: a faded
/// player clips exactly as it would at full opacity.
///
/// Part by part, so overlapping parts read more opaque than `alpha`, unless the
/// scene fades each player as one layer (`ss_scene_set_group_alpha`).
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_alpha(handle: *mut SsPlayer, alpha: f32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_alpha(alpha);
    }
}

/// Draw this one playhead `count` times, once at each member's placement: a crowd
/// that costs one player's evaluation and draw calls, however large. `count` 0
/// draws the player once again, where `ss_player_set_transform` put it. The
/// members are copied; `members` may be null when `count` is 0.
///
/// Everything else is shared: the frame, the events (reported once), the masks
/// and the effects. Each draw is issued for every member in turn, so where two
/// members overlap their parts interleave, and this face's stencil masks clip
/// correctly only where members do not overlap.
///
/// `SS_ERROR_INVALID_ARGUMENT` for a null or destroyed handle, a null `members`
/// with a `count`, or a `count` past `SS_MAX_CROWD_MEMBERS`; the crowd is left
/// as it was.
///
/// # Safety
/// `members` must be null or point at `count` readable `ss_crowd_member_t`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_crowd(handle: *mut SsPlayer, members: *const SsCrowdMember, count: u32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    if count > SS_MAX_CROWD_MEMBERS {
        return fail(SS_ERROR_INVALID_ARGUMENT, format!("a crowd of {count} is past SS_MAX_CROWD_MEMBERS ({SS_MAX_CROWD_MEMBERS})"));
    }
    let members = match (members.is_null(), count) {
        (_, 0) => &[][..],
        (true, _) => return fail(SS_ERROR_INVALID_ARGUMENT, "members is null"),
        (false, _) => unsafe { std::slice::from_raw_parts(members, count as usize) },
    };
    player.set_crowd_from(members.iter().map(|m| CrowdMember { x: m.x, y: m.y, scale_x: m.scale_x, scale_y: m.scale_y, rotation: m.rotation, alpha: m.alpha, tint: m.tint }));
    SS_OK
}

/// How many members `ss_player_set_crowd` last gave the player; 0 when it draws
/// once, and for a null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_crowd_count(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.crowd().len() as u32).unwrap_or(0)
}

/// The player-level fade in effect, after `ss_player_set_alpha` clamped it to
/// 0..1; `1` for a null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_alpha(handle: *mut SsPlayer) -> f32 {
    unsafe { player(handle) }.map(|p| p.alpha()).unwrap_or(1.0)
}

/// Player-level tint, `0xRRGGBB`, multiplied into every part after the PartColor
/// blend. `0xFFFFFF` — the default — leaves colours untouched. Mask coverage is
/// unaffected, as with `ss_player_set_alpha`.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_set_tint(handle: *mut SsPlayer, rgb: u32) {
    if let Some(player) = unsafe { player(handle) } {
        player.set_tint(rgb);
    }
}

/// The player-level tint as `0xRRGGBB`; `0xFFFFFF` for a null handle.
///
/// # Safety
/// `handle` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_tint(handle: *mut SsPlayer) -> u32 {
    unsafe { player(handle) }.map(|p| p.tint()).unwrap_or(0x00FF_FFFF)
}

/// Canvas size of the animation currently playing. Either out-pointer may be null.
///
/// # Safety
/// `width` / `height` must be null or point at writable `float`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_player_canvas_size(handle: *mut SsPlayer, width: *mut f32, height: *mut f32) -> i32 {
    let Some(player) = (unsafe { player(handle) }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "player handle is null or destroyed") };
    let Some((w, h)) = player.canvas_size() else { return fail(SS_ERROR_INVALID_ARGUMENT, "no animation is playing") };
    if let Some(out) = unsafe { width.as_mut() } {
        *out = w;
    }
    if let Some(out) = unsafe { height.as_mut() } {
        *out = h;
    }
    SS_OK
}

// --- per frame ------------------------------------------------------------

/// Advance every player in the scene by `delta_seconds` and build this frame's
/// GPU buffers. Call once per frame, before `ss_scene_render`.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_update(scene: *mut SsScene, delta_seconds: f32) {
    if let Some(scene) = unsafe { scene.as_mut() } {
        scene.host.update(delta_seconds);
    }
}

/// Acquire the swapchain image, draw the prepared frame into it, and present.
///
/// One pass covers every player, in ascending `ss_player_set_order`.
///
/// A lost/outdated surface is absorbed by reconfiguring: the call
/// returns `SS_OK` having skipped one frame.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_render(scene: *mut SsScene) -> i32 {
    let Some(scene) = (unsafe { scene.as_mut() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "scene is null") };
    match scene.host.render() {
        Ok(()) => SS_OK,
        Err(msg) => fail(SS_ERROR_GPU, msg),
    }
}

/// What the last frame cost. Writes `out` and returns
/// `SS_OK`, or leaves it untouched and reports the reason.
///
/// # Safety
/// `out` must point at a writable `ss_scene_stats_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_stats(scene: *mut SsScene, out: *mut SsSceneStats) -> i32 {
    let Some(scene) = (unsafe { scene.as_ref() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "scene is null") };
    let Some(out) = (unsafe { out.as_mut() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "out is null") };
    let stats = scene.host.stats();
    *out = SsSceneStats { players: stats.players, prims: stats.prims, draw_calls: stats.draw_calls, group_layers: stats.group_layers, uploaded_bytes: stats.uploaded_bytes, gpu_pass_time_ns: stats.gpu_pass_time_ns.unwrap_or(0) };
    SS_OK
}

/// Fade each player whose alpha is below 1 as one layer, composited at its
/// alpha, rather than part by part — so overlapping parts of a half-faded
/// character read half, not three quarters. Off by default.
///
/// Each player faded at once costs a render pass per frame and a layer the size
/// of the window (about 8 MiB at 1920x1080), counted in
/// `ss_scene_stats_t::group_layers`; turning it off frees them. Inside a layer
/// the parts blend against transparency rather than the window: Add, Mul and
/// Screen parts composite with the player's own parts alone. Kept across
/// `ss_scene_restore_device`.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_set_group_alpha(scene: *mut SsScene, on: bool) {
    if let Some(scene) = unsafe { scene.as_mut() } {
        scene.host.set_group_alpha(on);
    }
}

/// Whether `ss_scene_set_group_alpha` is on; `false` for a null scene.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_group_alpha(scene: *mut SsScene) -> bool {
    unsafe { scene.as_ref() }.is_some_and(|s| s.host.group_alpha())
}

/// Resize the swapchain, the depth/stencil buffer and the projection to a new
/// drawable size in **pixels**. Zero in either dimension is ignored, and a size
/// past the device's `max_texture_dimension_2d` draws at that limit.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_resize(scene: *mut SsScene, width: u32, height: u32) {
    if let Some(scene) = unsafe { scene.as_mut() } {
        scene.host.resize(width, height);
    }
}

/// Whether the driver has taken the GPU device away. False for a null
/// scene. While this is true `ss_scene_update` / `ss_scene_render` do nothing and
/// `ss_scene_resize` only records the size.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_is_device_lost(scene: *mut SsScene) -> bool {
    unsafe { scene.as_ref() }.is_some_and(|s| s.host.is_device_lost())
}

/// Rebuild the GPU stack after a device loss and restore every player drawing into
/// this window, resuming playback where it was interrupted.
///
/// `SS_ERROR_GPU` means the window has to be rebuilt from `ss_scene_create`.
///
/// # Safety
/// `scene` must be a live handle or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ss_scene_restore_device(scene: *mut SsScene) -> i32 {
    let Some(scene) = (unsafe { scene.as_mut() }) else { return fail(SS_ERROR_INVALID_ARGUMENT, "scene is null") };
    match scene.host.restore_device() {
        Ok(()) => SS_OK,
        Err(msg) => fail(SS_ERROR_GPU, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_strings_are_the_crate_constants_as_c_strings() {
        // SAFETY: both return a pointer to a static, NUL-terminated string.
        let (version, sdk) = unsafe { (CStr::from_ptr(ss_version()), CStr::from_ptr(ss_sdk_version())) };
        assert_eq!(version.to_str(), Ok(crate::VERSION));
        assert_eq!(sdk.to_str(), Ok(crate::SDK_VERSION));
    }

    /// The string slots hand C a pointer rather than a copy, so what is behind it
    /// has to be NUL-terminated and has to stay put until the next call on that
    /// slot. Neither half is visible from the C side until something reads past
    /// the end, and the reuse is what keeps `ss_player_event_at` from allocating
    /// once per event per frame — a `CString` field cannot be refilled, only
    /// replaced.
    ///
    /// Everything else in this module needs a window and a device, so this is the
    /// one thing here a test can reach.
    #[test]
    fn a_refilled_slot_stays_a_valid_c_string() {
        let mut slot = CScratch::default();

        assert_eq!(unsafe { CStr::from_ptr(slot.set("OnFootstep")) }.to_str().unwrap(), "OnFootstep");
        assert_eq!(unsafe { CStr::from_ptr(slot.set("")) }.to_bytes(), b"");

        // An interior NUL comes back empty: the tail past a NUL cannot reach C,
        // and handing over the head alone would be a different string wearing the
        // right name.
        assert_eq!(unsafe { CStr::from_ptr(slot.set("bad\0tail")) }.to_bytes(), b"");

        // A shorter refill reuses the buffer instead of allocating a new one,
        // which is the whole reason this type exists rather than a `CString`.
        let long = slot.set("a-command-id-considerably-longer-than-the-next-one");
        let short = slot.set("x");
        assert_eq!(long.addr(), short.addr(), "the slot was reallocated instead of refilled");
        assert_eq!(unsafe { CStr::from_ptr(short) }.to_str().unwrap(), "x");
    }

    /// A null handle reads as a freshly created player, so a caller that skips
    /// the null check sees the defaults rather than a value that hides something.
    #[test]
    fn placement_reads_on_a_null_handle_are_the_defaults() {
        let null = std::ptr::null_mut();
        let fresh = crate::SSPlayer::new();
        unsafe {
            assert_eq!(ss_player_is_visible(null), fresh.is_visible());
            assert_eq!(ss_player_is_culled(null), fresh.is_culled());
            assert_eq!(ss_player_alpha(null), fresh.alpha());
            assert_eq!(ss_player_order(null), fresh.order());
            assert_eq!(ss_player_tint(null), fresh.tint());
            assert_eq!(ss_player_crowd_count(null), fresh.crowd().len() as u32);
            assert!(!ss_scene_group_alpha(std::ptr::null_mut()), "a fresh scene fades part by part");
            // Setting one fails rather than doing nothing, as the track commands do.
            assert_eq!(ss_player_set_crowd(null, std::ptr::null(), 0), SS_ERROR_INVALID_ARGUMENT);
        }
    }

    /// A track or source read that has nothing to read answers what the section
    /// comment promises: 0, except the two reads where 0 is a real answer. A
    /// command fails rather than doing nothing.
    #[test]
    fn track_reads_with_nothing_to_read_answer_the_documented_values() {
        let null = std::ptr::null_mut();
        let name = c"walk";
        unsafe {
            assert_eq!(ss_player_track_count(null), 0);
            assert_eq!(ss_player_track_alpha(null, 0), 0.0);
            assert_eq!(ss_player_track_frame(null, 0), 0.0);
            assert_eq!(ss_player_track_blend(null, 0), SS_TRACK_BLEND_MIX);
            assert_eq!(ss_player_track_sync(null, 0), SS_TRACK_SYNC_FREE);
            assert_eq!(ss_player_track_fade_progress(null, 0), -1.0, "0 would read as a fade just started");
            assert_eq!(ss_player_track_main_source(null, 0), SS_INVALID_SOURCE, "0 would read as a handle");
            assert_eq!(ss_player_source_weight(null, 0), 0.0);
            assert_eq!(ss_player_source_frame(null, 0), 0.0);
            assert_eq!(ss_player_source_event_threshold(null, 0), 0.0);
            assert_eq!(ss_player_track_speed(null, 0), 0.0);
            assert_eq!(ss_player_track_frame_rate(null, 0), 0);
            assert!(!ss_player_track_frame_skip_enabled(null, 0));
            assert_eq!((ss_player_track_playback_direction(null, 0), ss_player_track_playback_style(null, 0)), (0, 0));
            assert_eq!(ss_player_track_loop_count(null, 0), 0, "no animation reads back a count of 0");
            assert!(!ss_player_is_track_finished(null, 0) && !ss_player_track_just_looped(null, 0));
            assert_eq!(ss_player_track_outgoing_event_threshold(null, 0), 0.0);

            assert_eq!(ss_player_set_track_frame_rate(null, 0, 24), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_frame_skip_enabled(null, 0, false), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_playback_direction(null, 0, 1, 1), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_loop_count(null, 0, 1), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_outgoing_event_threshold(null, 0, 0.5), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_animation(null, 1, name.as_ptr()), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_crossfade(null, 0, name.as_ptr(), 100.0), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(ss_player_set_track_sync(null, 0, SS_TRACK_SYNC_START), SS_ERROR_INVALID_ARGUMENT);
            let mut source = 7;
            assert_eq!(ss_player_add_track_source(null, 0, name.as_ptr(), 1.0, &mut source), SS_ERROR_INVALID_ARGUMENT);
            assert_eq!(source, 7, "out_source is untouched on failure");
            assert_eq!(ss_player_add_track_source(null, 0, name.as_ptr(), 1.0, std::ptr::null_mut()), SS_ERROR_INVALID_ARGUMENT);
        }
    }
}
