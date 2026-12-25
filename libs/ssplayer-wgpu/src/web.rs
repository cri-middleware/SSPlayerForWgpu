//! The "js" face: a `wasm-bindgen` wrapper that renders SpriteStudio
//! animations to HTML canvases via **WebGPU**.
//!
//! This module is the host: it owns the wgpu stack (instance / adapter / device
//! / queue / surfaces) and lends device and queue to [`SSScene`] and
//! [`SSPlayer`] each frame, driven by JS `requestAnimationFrame`.
//!
//! Three objects, one per resource scope:
//!
//! ```text
//! SsContextWeb one per page device + queue + SSRenderer (pipelines, atlases)
//! SsSurfaceWeb one per canvas wgpu::Surface + SSScene (projection, arena)
//! SsPlayerWeb any number SSPlayer (playback tree only)
//! ```
//!
//! **The device is asked for once and every canvas shares it.** Requesting one
//! per canvas would build N `GPUDevice`s for a page of N elements and re-upload
//! the same atlas into each, since nothing is shared across devices.
//!
//! Everything lives in one `Rc<RefCell<WebContext>>` and the exported types are
//! generation-tagged handles into it ([`crate::roster`]), for the reason the C
//! face has the same design: JS cannot hold a Rust `&mut`, and a
//! stale handle must resolve to "destroyed" rather than to its successor. One
//! cell rather than one per object means no borrow can be held across another.
//!
//! Embedded ssab is the natural web form: the atlas PNGs ride inside
//! the `.ssab`, so a single fetched file needs no sibling image files. **The
//! decoding of those PNGs is the browser's job here, not the player's** — the
//! `web` feature carries no image decoder, because one is already installed on
//! every page. [`SsPlayerWeb::embedded_textures`] hands out the encoded bytes and
//! [`SsContextWeb::add_texture_from_bytes`] runs them through `createImageBitmap`.

use crate::events::{SignalValue, SsEvent};
use crate::fit::{Align, Fit, Placement, Rect};
use crate::pack::SSPack;
use crate::player::{AssetLoader, BlendOp, CrowdMember, MAX_CROWD_MEMBERS, MissingKind, OverridePriority, PlaybackDirection, PlaybackStyle, SSPlayer};
use crate::renderer::{AlphaMode, Retention, SSRenderer, texture_extent_error};
use crate::roster::{Roster, Slot, SlotId};
use crate::scene::{MaskBackend, SSScene, SceneConfig};
use crate::surface::{STENCIL_FORMAT, Swapchain};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wasm_bindgen::prelude::*;

/// Why a texture-override call on `player` names nothing it can replace.
fn unreplaceable(player: &SSPlayer, pack: Option<&str>, name: &str) -> JsValue {
    if player.replaceable_cellmap_names(None).is_none() {
        return js_error("no pack is loaded");
    }
    let pack = pack.map_or_else(|| "the selected pack".to_string(), |pack| format!("pack \"{pack}\""));
    js_error(format!("{pack} has no cellmap or texture named \"{name}\""))
}

/// A JS `Error` carrying `message`, which is what every rejection and throw of
/// this face is, so a page's `catch` gets a stack and `e.message`.
fn js_error(message: impl AsRef<str>) -> JsValue {
    js_sys::Error::new(message.as_ref()).into()
}

/// Map a runtime error into a JS `Error`, worded for a person.
fn js_err<E: core::fmt::Display>(e: E) -> JsValue {
    js_error(e.to_string())
}

/// The error a handle raises once the thing it names is gone. Not a panic: JS
/// keeps references alive in closures and event listeners, so a call arriving
/// after `destroy()` is ordinary rather than exceptional.
fn gone(what: &str) -> JsValue {
    js_error(format!("this {what} has been destroyed"))
}

/// How a canvas composites with the page behind it.
///
/// **Premultiplied, always.** A canvas on a page is a box in a layout, not a
/// window: the transparent parts of a frame have to let the page through, or an
/// element dropped onto a coloured card is a black rectangle over it. Nothing is
/// converted for this — the whole pipeline already produces premultiplied pixels,
/// which is also why `createImageBitmap` is asked for premultiplied bitmaps.
///
/// Not read off `SurfaceCapabilities`: wgpu's WebGPU backend reports `[Opaque]`
/// there and accepts `PreMultiplied` in `configure` anyway, mapping it onto the
/// canvas context's `alphaMode: "premultiplied"`, so picking the first reported
/// mode would make every element an opaque box.
const PAGE_ALPHA_MODE: wgpu::CompositeAlphaMode = wgpu::CompositeAlphaMode::PreMultiplied;

/// Decode encoded image bytes with **the browser's** decoder, and a format it does
/// not read (TGA) with the player's, where the build has it.
///
/// `createImageBitmap` decodes off the main thread and premultiplies on the way,
/// which is why the web face ships no decoder of its own: `image` would cost wasm
/// size to do the same job worse, on the main thread. The premultiply matters as
/// much as the decode — the whole pipeline composites premultiplied,
/// and this is the WebGPU equivalent of the WebGL player's
/// `UNPACK_PREMULTIPLY_ALPHA_WEBGL` (`SSWebGLResourceManager.createTextureFromSource`).
async fn decode_image(bytes: &[u8]) -> Result<web_sys::ImageBitmap, JsValue> {
    let window = web_sys::window().ok_or_else(|| js_error("no `window` (this face needs a document)"))?;
    let parts = js_sys::Array::new();
    parts.push(&js_sys::Uint8Array::from(bytes));
    let blob = web_sys::Blob::new_with_u8_array_sequence(parts.as_ref())?;

    let options = web_sys::ImageBitmapOptions::new();
    options.set_premultiply_alpha(web_sys::PremultiplyAlpha::Premultiply);
    let promise = window.create_image_bitmap_with_blob_and_image_bitmap_options(&blob, &options)?;
    #[cfg(feature = "embedded")]
    let promise = match wasm_bindgen_futures::JsFuture::from(promise.clone()).await {
        Ok(_) => promise,
        Err(error) => {
            let Ok(image) = crate::decode::decode_image(bytes) else { return Err(error) };
            let rgba = image.to_rgba8();
            let data = web_sys::ImageData::new_with_u8_clamped_array_and_sh(wasm_bindgen::Clamped(rgba.as_raw()), rgba.width(), rgba.height())?;
            window.create_image_bitmap_with_image_data_and_image_bitmap_options(&data, &options)?
        }
    };

    wasm_bindgen_futures::JsFuture::from(promise).await?.dyn_into::<web_sys::ImageBitmap>().map_err(|_| js_error("createImageBitmap did not return an ImageBitmap"))
}

/// Report a recoverable problem: one missing atlas or sub-pack should cost you
/// that one thing, not the character.
fn warn(message: &str) {
    web_sys::console::warn_1(&JsValue::from_str(message));
}

/// The absolute URL relative references are resolved against: whatever base is in
/// force, or the document's base URL (`document.baseURI`, which honours a
/// `<base href>`) when there is none.
///
/// A base is resolved against the page because it may itself be relative — a host
/// calling `loadSsab(bytes, null, 'assets/overall/')` is giving a page-relative
/// directory, and `URL(relative, base)` requires an absolute base.
///
/// An absolute base is taken **without consulting the document**, so a host that
/// supplied a full URL is served even where there is no document to resolve
/// against. Only a relative one needs the page, and only then is its absence a
/// reason to give up — which is what the caller's warning goes on to say.
fn resolved_base(base_url: Option<&str>) -> Option<String> {
    let document = || web_sys::window()?.document()?.base_uri().ok().flatten();
    match base_url {
        Some(base) => match web_sys::Url::new(base) {
            Ok(url) => Some(url.href()),
            Err(_) => Some(web_sys::Url::new_with_base(base, &document()?).ok()?.href()),
        },
        None => document(),
    }
}

/// `url` resolved against the base in force, into something `fetch` can take.
fn absolute_url(url: &str, base_url: Option<&str>) -> Option<String> {
    Some(web_sys::Url::new_with_base(url, &resolved_base(base_url)?).ok()?.href())
}

/// Fetch every path **once**, in parallel, resolved against `base_url` (or the
/// document's URL).
///
/// Used for both of the things a pack asks the host to go and get: its atlases
/// and the sibling `.ssab`s its instance parts play from.
///
/// One request per path rather than per requester: `external_textures()` can
/// name an image a cellmap already named, under a different hash, and two packs
/// can reference a third — neither must become two downloads. `allSettled`
/// rather than `all` so a single 404 costs one file instead of every file.
async fn fetch_files(paths: &[String], base_url: Option<&str>) -> HashMap<String, Rc<[u8]>> {
    let mut out = HashMap::new();
    let Some(window) = web_sys::window() else {
        warn("[ssplayer-wgpu] no `window`: nothing can be fetched");
        return out;
    };
    let base = resolved_base(base_url);

    let requests = js_sys::Array::new();
    let mut ordered: Vec<&String> = Vec::new();
    for path in paths {
        let url = match base.as_deref().and_then(|base| web_sys::Url::new_with_base(path, base).ok()) {
            Some(url) => url.href(),
            None => {
                warn(&format!("[ssplayer-wgpu] {path}: cannot resolve against a base URL; pass `baseUrl` to loadSsab"));
                continue;
            }
        };
        requests.push(&window.fetch_with_str(&url));
        ordered.push(path);
    }
    if ordered.is_empty() {
        return out;
    }

    let settled = match wasm_bindgen_futures::JsFuture::from(js_sys::Promise::all_settled(&requests)).await {
        Ok(value) => js_sys::Array::from(&value),
        Err(e) => {
            warn(&format!("[ssplayer-wgpu] fetch failed: {e:?}"));
            return out;
        }
    };

    // Second round: the bodies. `Response` resolving says nothing about the body
    // having arrived, and `allSettled` again so one truncated response is one
    // missing atlas.
    let bodies = js_sys::Array::new();
    let mut with_body: Vec<&String> = Vec::new();
    for (i, path) in ordered.iter().enumerate() {
        let entry = settled.get(i as u32);
        let value = js_sys::Reflect::get(&entry, &JsValue::from_str("value")).unwrap_or(JsValue::UNDEFINED);
        let Ok(response) = value.dyn_into::<web_sys::Response>() else {
            warn(&format!("[ssplayer-wgpu] {path}: fetch rejected"));
            continue;
        };
        if !response.ok() {
            warn(&format!("[ssplayer-wgpu] {path}: HTTP {}", response.status()));
            continue;
        }
        match response.array_buffer() {
            Ok(promise) => {
                bodies.push(&promise);
                with_body.push(path);
            }
            Err(e) => warn(&format!("[ssplayer-wgpu] {path}: {e:?}")),
        }
    }
    if with_body.is_empty() {
        return out;
    }

    let settled = match wasm_bindgen_futures::JsFuture::from(js_sys::Promise::all_settled(&bodies)).await {
        Ok(value) => js_sys::Array::from(&value),
        Err(e) => {
            warn(&format!("[ssplayer-wgpu] body read failed: {e:?}"));
            return out;
        }
    };
    for (i, path) in with_body.iter().enumerate() {
        let entry = settled.get(i as u32);
        let value = js_sys::Reflect::get(&entry, &JsValue::from_str("value")).unwrap_or(JsValue::UNDEFINED);
        match value.dyn_into::<js_sys::ArrayBuffer>() {
            Ok(buffer) => {
                out.insert((*path).clone(), Rc::from(js_sys::Uint8Array::new(&buffer).to_vec()));
            }
            Err(_) => warn(&format!("[ssplayer-wgpu] {path}: body could not be read")),
        }
    }
    out
}

#[wasm_bindgen(typescript_custom_section)]
const ASSET_READER_TS: &str = r#"
/** One file, as a host reader hands it over: `null` / `undefined` is "not here". */
export type SsAssetBytes = ArrayBuffer | Uint8Array | Blob | null | undefined;
/**
 * Stands in for `fetch` in a load. `url` is absolute, resolved exactly as the
 * fetch would have been, so a host keys its files by the URL it gave `load`.
 */
export type SsAssetReader = (url: string) => SsAssetBytes | Promise<SsAssetBytes>;
"#;

/// [`fetch_files`] with the host's `read` in place of `fetch`.
///
/// For files a page holds but cannot fetch: a dropped folder, an archive it
/// unpacked. Each path is resolved against `base_url` exactly as a fetch would
/// be, and `read` is handed that absolute URL. The texture keys are hashed from
/// the same URLs, so they are as distinct as fetched ones: two folders dropped
/// under two bases are two sets of images, even when both name `spritemap1.png`.
///
/// `read` answers an `ArrayBuffer`, a `Uint8Array` or a `Blob` (a dropped `File`
/// is one), or a promise of one. `null` / `undefined` means the reader does not
/// have the file, and the walk reports it the same way as a 404.
async fn read_files(read: &js_sys::Function, paths: &[String], base_url: Option<&str>) -> HashMap<String, Rc<[u8]>> {
    let mut out = HashMap::new();
    let base = resolved_base(base_url);

    let answers = js_sys::Array::new();
    let mut ordered: Vec<&String> = Vec::new();
    for path in paths {
        let url = match base.as_deref().and_then(|base| web_sys::Url::new_with_base(path, base).ok()) {
            Some(url) => url.href(),
            None => {
                warn(&format!("[ssplayer-wgpu] {path}: cannot resolve against a base URL; pass `baseUrl` to loadSsab"));
                continue;
            }
        };
        // A reader that throws costs that one file, as a rejection does.
        let answer = match read.call1(&JsValue::NULL, &JsValue::from_str(&url)) {
            Ok(value) => js_sys::Promise::resolve(&value),
            Err(e) => js_sys::Promise::reject(&e),
        };
        answers.push(&answer);
        ordered.push(path);
    }
    if ordered.is_empty() {
        return out;
    }

    let settled = match wasm_bindgen_futures::JsFuture::from(js_sys::Promise::all_settled(&answers)).await {
        Ok(value) => js_sys::Array::from(&value),
        Err(e) => {
            warn(&format!("[ssplayer-wgpu] read failed: {e:?}"));
            return out;
        }
    };

    // Second round, for the Blobs: their bytes are a promise of their own.
    let bodies = js_sys::Array::new();
    let mut with_body: Vec<&String> = Vec::new();
    for (i, path) in ordered.iter().enumerate() {
        let entry = settled.get(i as u32);
        let field = |name: &str| js_sys::Reflect::get(&entry, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED);
        if field("status").as_string().as_deref() == Some("rejected") {
            warn(&format!("[ssplayer-wgpu] {path}: read rejected: {:?}", field("reason")));
            continue;
        }
        let value = field("value");
        if value.is_null() || value.is_undefined() {
            continue;
        }
        match value.dyn_ref::<web_sys::Blob>() {
            Some(blob) => bodies.push(&blob.array_buffer()),
            None => bodies.push(&js_sys::Promise::resolve(&value)),
        };
        with_body.push(path);
    }
    if with_body.is_empty() {
        return out;
    }

    let settled = match wasm_bindgen_futures::JsFuture::from(js_sys::Promise::all_settled(&bodies)).await {
        Ok(value) => js_sys::Array::from(&value),
        Err(e) => {
            warn(&format!("[ssplayer-wgpu] body read failed: {e:?}"));
            return out;
        }
    };
    for (i, path) in with_body.iter().enumerate() {
        let entry = settled.get(i as u32);
        let value = js_sys::Reflect::get(&entry, &JsValue::from_str("value")).unwrap_or(JsValue::UNDEFINED);
        let bytes = match value.dyn_ref::<js_sys::ArrayBuffer>() {
            Some(buffer) => Some(js_sys::Uint8Array::new(buffer).to_vec()),
            None => value.dyn_ref::<js_sys::Uint8Array>().map(js_sys::Uint8Array::to_vec),
        };
        match bytes {
            Some(bytes) => {
                out.insert((*path).clone(), Rc::from(bytes));
            }
            None => warn(&format!("[ssplayer-wgpu] {path}: the reader answered neither an ArrayBuffer, a Uint8Array nor a Blob")),
        }
    }
    out
}

/// Request a device and subscribe to its `GPUDevice.lost`. The returned
/// flag flips when the browser drops the device — which it does on its own schedule
/// (backgrounded tab, GPU process crash, driver reset), so a long-lived ad creative
/// has to expect it. Once set, the host is meant to call [`SsContextWeb::restore_device`].
async fn request_device(adapter: &wgpu::Adapter) -> Result<(wgpu::Device, wgpu::Queue, Arc<AtomicBool>), JsValue> {
    // GPU timing when the browser offers it — Chrome gates
    // `timestamp-query` behind a flag on some platforms, so this must not be
    // required, only taken when available.
    let device_desc = wgpu::DeviceDescriptor { required_features: adapter.features() & wgpu::Features::TIMESTAMP_QUERY, ..Default::default() };
    let (device, queue) = adapter.request_device(&device_desc).await.map_err(js_err)?;
    let lost = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&lost);
    device.set_device_lost_callback(move |_reason, _message| flag.store(true, Ordering::Relaxed));
    Ok((device, queue, lost))
}

/// Ask the instance for an adapter.
///
/// No `compatible_surface`: the device is page-scoped and is requested before any
/// canvas exists. A browser exposes one adapter for the page, so pinning it to the
/// first canvas would constrain nothing and would force surface creation to come first.
async fn request_adapter(instance: &wgpu::Instance) -> Result<wgpu::Adapter, JsValue> {
    instance
        .request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::default(), compatible_surface: None, force_fallback_adapter: false, apply_limit_buckets: false })
        .await
        .map_err(|_| js_error("no WebGPU adapter (this browser/GPU may not support WebGPU)"))
}

/// One canvas: its swapchain and the scene drawn into it.
struct SurfaceEntry {
    /// Always with a stencil buffer: masks rely on one being present.
    swapchain: Swapchain,
    scene: SSScene,
    /// The players drawn into this canvas. The scene borrows them per frame
    /// rather than owning them, so the owner is the host — here.
    players: Roster<SSPlayer>,
}

/// Everything the page owns. One instance behind an `Rc<RefCell<_>>`; the
/// exported types are handles into it.
struct WebContext {
    /// Device-scoped renderer: pipelines, sampler and the atlas
    /// cache. **Every surface and player on the page shares this one**, so the
    /// same character in two canvases is uploaded once.
    renderer: SSRenderer,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surfaces: Roster<SurfaceEntry>,
    /// Kept so a lost device can be replaced without rebuilding the canvases'
    /// surfaces (a canvas context outlives the device it was configured with).
    adapter: wgpu::Adapter,
    /// Set from `GPUDevice.lost`. While it is set every `frame` is a no-op —
    /// each GPU object on the page is dead until `restoreDevice`.
    device_lost: Arc<AtomicBool>,
    /// The **encoded** bytes behind every texture supplied through
    /// [`SsContextWeb::add_texture_from_bytes`], kept so a device loss can be
    /// repaired without the page re-fetching or re-reading anything.
    ///
    /// Affordable precisely because they are encoded: a 2048² atlas is a few
    /// hundred KB here against the 16 MB its pixels would take under
    /// [`Retention::Retain`].
    encoded_textures: HashMap<u32, Rc<[u8]>>,
    /// Kept last: the instance must outlive the surfaces it created.
    instance: wgpu::Instance,
}

impl WebContext {
    /// Build a surface + scene for `canvas`.
    fn add_surface(&mut self, canvas: web_sys::HtmlCanvasElement) -> Result<SlotId, JsValue> {
        let size = (canvas.width(), canvas.height());
        let surface = self.instance.create_surface(wgpu::SurfaceTarget::Canvas(canvas)).map_err(js_err)?;
        let swapchain = Swapchain::new(&self.device, &self.adapter, surface, size, Some(PAGE_ALPHA_MODE), true).ok_or_else(|| js_error("the adapter cannot present to this canvas"))?;

        // The scene is format-specific; the renderer is not, which is
        // what lets canvases with different formats share one of it.
        let mut scene = SSScene::new(&self.device, &SceneConfig { color_format: swapchain.format(), stencil_format: Some(STENCIL_FORMAT), mask: MaskBackend::Stencil });
        let (width, height) = swapchain.size();
        scene.set_viewport(&self.queue, width as f32, height as f32, false);

        Ok(self.surfaces.insert(SurfaceEntry { swapchain, scene, players: Roster::default() }))
    }

    /// Upload a decoded `bitmap` and register it under `hash`.
    ///
    /// Goes through [`SSRenderer::set_texture`] rather than `upload_texture`
    /// because the pixels never pass through Rust: `copyExternalImageToTexture`
    /// moves them from the browser's decoded image straight into the texture,
    /// with none of the CPU premultiply pass (and none of its 16 MB temporary)
    /// that `upload_texture` needs. The renderer only borrows the view
    /// — and since wgpu handles are refcounted, dropping our `Texture` here is
    /// fine: the view it hands over keeps it alive.
    ///
    /// Refuses a bitmap the device cannot hold — past its
    /// `max_texture_dimension_2d`, or empty, which is also what a closed one
    /// reports — before anything changes. wgpu would raise it as a validation
    /// error, whose default handler aborts the wasm instance and takes every
    /// player on the page with it.
    fn set_texture_from_bitmap(&mut self, hash: u32, bitmap: &web_sys::ImageBitmap) -> Result<(), JsValue> {
        let (width, height) = (bitmap.width(), bitmap.height());
        if let Some(why) = texture_extent_error(&self.device, (width, height)) {
            return Err(js_error(format!("{why} (a closed ImageBitmap reports 0x0)")));
        }
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("SpriteStudio Atlas (ImageBitmap)"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // RENDER_ATTACHMENT is not a use of ours: WebGPU requires it of any
            // `copyExternalImageToTexture` destination.
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });

        self.queue.copy_external_image_to_texture(
            &wgpu::CopyExternalImageSourceInfo { source: wgpu::ExternalImageSource::ImageBitmap(bitmap.clone()), origin: wgpu::Origin2d::ZERO, flip_y: false },
            wgpu::CopyExternalImageDestInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
                color_space: wgpu::PredefinedColorSpace::Srgb,
                // The bitmap was asked for premultiplied and the destination is
                // declared premultiplied, so the copy converts nothing.
                premultiplied_alpha: true,
            },
            size,
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.renderer.set_texture(&self.device, hash, &view, (width, height), AlphaMode::Premultiplied);
        Ok(())
    }
}

/// The page's WebGPU context: **one adapter, one device, one [`SSRenderer`]**,
/// shared by every canvas and every player on the page.
///
/// ```js
/// const ctx = await SsContextWeb.create();
/// const surf = ctx.createSurface(canvas);
/// const player = surf.createPlayer();
/// await player.loadSsab(bytes);
/// player.setAnimation('idle');
/// player.play();
/// ```
#[wasm_bindgen]
pub struct SsContextWeb {
    inner: Rc<RefCell<WebContext>>,
}

#[wasm_bindgen]
impl SsContextWeb {
    /// Initialise WebGPU for the page. Rejects if the browser has no WebGPU
    /// adapter/device (the caller should surface a fallback message).
    ///
    /// Call this **once per page** and share the result. Calling it twice builds
    /// two devices, and nothing is shared between them.
    pub async fn create() -> Result<SsContextWeb, JsValue> {
        console_error_panic_hook::set_once();

        let mut instance_desc = wgpu::InstanceDescriptor::new_without_display_handle();
        instance_desc.backends = wgpu::Backends::BROWSER_WEBGPU;
        let instance = wgpu::Instance::new(instance_desc);
        let adapter = request_adapter(&instance).await?;
        let (device, queue, device_lost) = request_device(&adapter).await?;
        let renderer = SSRenderer::new(&device);

        Ok(SsContextWeb { inner: Rc::new(RefCell::new(WebContext { renderer, device, queue, surfaces: Roster::default(), adapter, device_lost, encoded_textures: HashMap::new(), instance })) })
    }

    /// Attach a canvas and get the scene that draws into it. Any number of
    /// canvases may share this context.
    #[wasm_bindgen(js_name = createSurface)]
    pub fn create_surface(&self, canvas: web_sys::HtmlCanvasElement) -> Result<SsSurfaceWeb, JsValue> {
        let id = self.inner.borrow_mut().add_surface(canvas)?;
        Ok(SsSurfaceWeb { ctx: Rc::clone(&self.inner), id })
    }

    /// Supply a texture under a `textureRefs` entry's `key`, from **raw straight-alpha RGBA**.
    ///
    /// Device-scoped, so it covers every canvas and every player at once — which
    /// is exactly why it is here and not on a surface or a player.
    ///
    /// Prefer [`SsContextWeb::add_texture_from_bytes`] when what you have is an
    /// encoded image: this path premultiplies on the CPU and keeps the pixels for
    /// device-loss recovery, so a 2048² atlas costs two 16 MB passes through wasm
    /// memory that `createImageBitmap` does not.
    ///
    /// Throws, uploading nothing, when `rgba` is not `width * height * 4` bytes or
    /// the device cannot hold the texture (past its `max_texture_dimension_2d`).
    #[wasm_bindgen(js_name = addTexture)]
    pub fn add_texture(&self, key: u32, rgba: &[u8], width: u32, height: u32) -> Result<(), JsValue> {
        let ctx = &mut *self.inner.borrow_mut();
        let WebContext { renderer, device, queue, encoded_textures, .. } = ctx;
        if let Some(why) = texture_extent_error(device, (width, height)) {
            return Err(js_error(&why));
        }
        // Inside the device's limit, so the product cannot overflow.
        if rgba.len() != (width as usize) * (height as usize) * 4 {
            return Err(js_error(format!("{} bytes do not fill a {width}x{height} RGBA8 texture", rgba.len())));
        }
        // One key, one supplier: whichever path registered it last owns the
        // recovery too, so the other's retained source must go.
        encoded_textures.remove(&key);
        renderer.upload_texture(device, queue, key, rgba, (width, height), Retention::Retain);
        Ok(())
    }

    /// Supply a texture under its `key` from **encoded image bytes** (PNG) — the main
    /// texture path of this face.
    ///
    /// Both `.ssab` forms end here. An embedded pack's atlases come from
    /// [`SsPlayerWeb::embedded_textures`] and need no fetch; a reference pack's
    /// come from fetching each [`SsPlayerWeb::texture_refs`] entry whose
    /// `embedded` is false, resolved against the `.ssab`'s own URL — which is how
    /// this face supports both forms without carrying a decoder.
    ///
    /// The bytes are kept (they are the encoded image, not the pixels) so
    /// [`SsContextWeb::restore_device`] can rebuild this texture on its own.
    #[wasm_bindgen(js_name = addTextureFromBytes)]
    pub async fn add_texture_from_bytes(&self, key: u32, bytes: Vec<u8>) -> Result<(), JsValue> {
        upload_encoded(&self.inner, key, Rc::from(bytes)).await
    }

    /// Supply a texture under its `key` from an `ImageBitmap` the **page** decoded.
    ///
    /// For a host with its own asset pipeline — the analogue of
    /// [`crate::SSRenderer::set_texture`]. The bitmap must be premultiplied
    /// (`createImageBitmap(blob, { premultiplyAlpha: 'premultiply' })`), which is
    /// what the whole pipeline composites in.
    ///
    /// Device loss is the supplier's to repair on this path, exactly as on the
    /// Rust one: nothing is retained here, so the page registers it again after
    /// [`SsContextWeb::restore_device`]. Use
    /// [`SsContextWeb::add_texture_from_bytes`] to be spared that.
    ///
    /// Throws, registering nothing, for a bitmap the device cannot hold — past
    /// its `max_texture_dimension_2d`, or closed.
    #[wasm_bindgen(js_name = addTextureFromBitmap)]
    pub fn add_texture_from_bitmap(&self, key: u32, bitmap: &web_sys::ImageBitmap) -> Result<(), JsValue> {
        let ctx = &mut *self.inner.borrow_mut();
        ctx.set_texture_from_bitmap(key, bitmap)?;
        ctx.encoded_textures.remove(&key);
        Ok(())
    }

    /// Whether an atlas is already registered for `key`.
    ///
    /// The texture map is device-scoped, so this answers for the
    /// whole page: it is how a page that decodes atlases itself keeps "N players of
    /// one pack decode its atlas once between them" true. The
    /// player-side flush gets that for free (it filters before the decode); a
    /// page supplying textures itself has to ask.
    #[wasm_bindgen(js_name = hasTexture)]
    pub fn has_texture(&self, key: u32) -> bool {
        self.inner.borrow().renderer.texture_size(key).is_some()
    }

    /// Whether the browser has taken the WebGPU device away. While
    /// this is true every surface's `frame` is a no-op; call
    /// [`SsContextWeb::restore_device`] to bring the whole page back.
    #[wasm_bindgen(js_name = isDeviceLost)]
    pub fn is_device_lost(&self) -> bool {
        self.inner.borrow().device_lost.load(Ordering::Relaxed)
    }

    /// This player's version.
    #[wasm_bindgen(getter)]
    pub fn version(&self) -> String {
        crate::VERSION.to_owned()
    }

    /// The SpriteStudio-SDK version whose runtime this build links, written as
    /// its release tag (`v7.0.0`), or `local` from a plain `cargo build`. The
    /// package carries the same string in `wasm/VERSION`.
    #[wasm_bindgen(getter, js_name = sdkVersion)]
    pub fn sdk_version(&self) -> String {
        crate::SDK_VERSION.to_owned()
    }

    /// Rebuild the page's WebGPU stack after a device loss and restore every
    /// surface and player on it (pipelines, buffers, atlases, projections) —
    /// playback continues from the frame it was interrupted on, with no re-fetch
    /// of any `.ssab` and no re-fetch of any atlas.
    ///
    /// **One call for the page**, however many canvases it holds.
    ///
    /// Rejects if WebGPU is gone for good, or if the new adapter cannot present a
    /// surface's baked format (then the host should rebuild from `create`).
    #[wasm_bindgen(js_name = restoreDevice)]
    pub async fn restore_device(&self) -> Result<(), JsValue> {
        // Nothing is borrowed across these awaits: a `RefMut` held over a yield
        // point would still be held when JS re-enters through a rAF callback.
        let instance = self.inner.borrow().instance.clone();
        let adapter = request_adapter(&instance).await?;
        let (device, queue, device_lost) = request_device(&adapter).await?;

        let encoded: Vec<(u32, Rc<[u8]>)> = {
            let ctx = &mut *self.inner.borrow_mut();
            // Device-scoped first, then each target, then each player's atlases.
            ctx.renderer.restore_device(&device, &queue);
            for surface in ctx.surfaces.iter_mut() {
                if !surface.swapchain.presents_on(&adapter) {
                    return Err(js_error("the restored adapter cannot present a canvas's original surface format; rebuild the context"));
                }
                surface.swapchain.restore(&device, &adapter);
                surface.scene.restore_device(&device, &queue);
                for player in surface.players.iter_mut() {
                    player.restore_textures(&mut ctx.renderer, &device, &queue);
                }
                // `restore_device` re-applies the viewport the scene last saw, which is
                // stale if the canvas was resized while the device was gone (`resize`
                // only records the size then). The swapchain's is authoritative — re-apply it.
                let (width, height) = surface.swapchain.size();
                surface.scene.set_viewport(&queue, width as f32, height as f32, false);
            }

            ctx.adapter = adapter;
            ctx.device = device;
            ctx.queue = queue;
            ctx.device_lost = device_lost;
            ctx.encoded_textures.iter().map(|(&hash, bytes)| (hash, Rc::clone(bytes))).collect()
        };

        // The atlases this context decoded itself went with the old device:
        // `set_texture` is the supplier's to repair, and here the
        // supplier is us. Re-decoding is why the encoded bytes were kept — the
        // page fetches nothing. Last, so that a hash claimed by both an explicit
        // supply and an embedded pack ends up where it was before the loss:
        // `addTextureFrom*` overwrites, on this path as on the first one.
        for (hash, bytes) in encoded {
            upload_encoded(&self.inner, hash, bytes).await?;
        }
        Ok(())
    }

    /// How many canvases this context currently drives (diagnostic).
    #[wasm_bindgen(js_name = surfaceCount)]
    pub fn surface_count(&self) -> usize {
        self.inner.borrow().surfaces.len()
    }
}

/// Decode `bytes` in the browser, upload the result under `hash` and retain the
/// bytes for device-loss recovery.
///
/// A free function because both faces need it: the context supplies textures the
/// page hands over, and a player supplies its own pack's. Takes an
/// `Rc` so the restore path can re-run it without copying every retained atlas.
/// Nothing is borrowed across the await — a `RefMut` held over a yield point
/// would still be held when JS re-enters through a rAF callback.
async fn upload_encoded(ctx: &Rc<RefCell<WebContext>>, hash: u32, bytes: Rc<[u8]>) -> Result<(), JsValue> {
    let bitmap = decode_image(&bytes).await?;
    let supplied = {
        let ctx = &mut *ctx.borrow_mut();
        let supplied = ctx.set_texture_from_bitmap(hash, &bitmap);
        if supplied.is_ok() {
            ctx.encoded_textures.insert(hash, bytes);
        }
        supplied
    };
    // Ours to decode, ours to release: the copy captured the pixels already.
    bitmap.close();
    supplied
}

/// One canvas and the scene drawn into it. Holds **any number of
/// players**, composited in ascending `order` in a single render pass.
#[wasm_bindgen]
pub struct SsSurfaceWeb {
    ctx: Rc<RefCell<WebContext>>,
    id: SlotId,
}

#[wasm_bindgen]
impl SsSurfaceWeb {
    /// Add a player to this canvas. Players hold no GPU resource of their own, so a canvas with a dozen characters still costs one device,
    /// one renderer and one scene.
    #[wasm_bindgen(js_name = createPlayer)]
    pub fn create_player(&self) -> Result<SsPlayerWeb, JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        let entry = ctx.surfaces.get_mut(self.id).ok_or_else(|| gone("surface"))?;
        let id = entry.players.insert(SSPlayer::new());
        Ok(SsPlayerWeb { ctx: Rc::clone(&self.ctx), surface: self.id, id, loading: Cell::new(false) })
    }

    /// Advance every player on this canvas by `dt` seconds and render one frame.
    ///
    /// A no-op while the device is lost — every GPU object it would touch is
    /// dead. The host polls [`SsContextWeb::is_device_lost`] and calls
    /// `restoreDevice` to resume.
    pub fn frame(&self, dt: f32) -> Result<(), JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        if ctx.device_lost.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Split the borrow: the scene needs `&mut` on itself *and* on the
        // renderer, which live in different fields of the same struct.
        let WebContext { renderer, device, queue, surfaces, .. } = ctx;
        let entry = surfaces.get_mut(self.id).ok_or_else(|| gone("surface"))?;

        entry.scene.update_with(renderer, device, queue, dt, entry.players.slots_mut(), Slot::value_mut);
        // A lost surface (a tab restore, say) is configured again and the frame
        // skipped; the transparent clear is what lets the page show through.
        entry.swapchain.render(device, queue, renderer, &mut entry.scene, wgpu::Color::TRANSPARENT, "ss-web frame").map_err(JsValue::from_str)
    }

    /// Resize the swapchain, the stencil buffer and the projection to the
    /// canvas's new pixel size.
    pub fn resize(&self, width: u32, height: u32) {
        let ctx = &mut *self.ctx.borrow_mut();
        let lost = ctx.device_lost.load(Ordering::Relaxed);
        let WebContext { device, queue, surfaces, .. } = ctx;
        let Some(entry) = surfaces.get_mut(self.id) else { return };
        // Zero draws at 1 x 1 rather than being ignored, as the native host
        // ignores it: configuring sets the canvas's own size, so a canvas the page
        // set to zero is put back in step with its swapchain and stencil buffer.
        // While the device is gone the new size is only recorded; `restoreDevice`
        // configures the surface and the stencil from it on the way back.
        entry.swapchain.resize(device, width, height, lost);
        if !lost {
            let (width, height) = entry.swapchain.size();
            entry.scene.set_viewport(queue, width as f32, height as f32, false);
        }
    }

    /// Fade each player whose alpha is below 1 as one layer, composited at its
    /// alpha, rather than part by part — so overlapping parts of a half-faded
    /// character read half, not three quarters. Off by default.
    ///
    /// Each player faded at once costs a render pass per frame and a layer the
    /// size of the canvas (about 8 MiB at 1920x1080), counted in
    /// `stats().groupLayers`; turning it off frees them. Inside a layer the parts
    /// blend against transparency rather than the page: Add, Mul and Screen
    /// parts composite with the player's own parts alone.
    #[wasm_bindgen(js_name = setGroupAlpha)]
    pub fn set_group_alpha(&self, on: bool) -> Result<(), JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        let entry = ctx.surfaces.get_mut(self.id).ok_or_else(|| gone("surface"))?;
        entry.scene.set_group_alpha(on);
        Ok(())
    }

    /// Whether `setGroupAlpha` is on.
    #[wasm_bindgen(js_name = groupAlpha)]
    pub fn group_alpha(&self) -> Result<bool, JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        let entry = ctx.surfaces.get_mut(self.id).ok_or_else(|| gone("surface"))?;
        Ok(entry.scene.group_alpha())
    }

    /// What the last frame cost, as a plain JS object.
    ///
    /// `gpuPassTimeNs` is `undefined` unless the browser granted
    /// `timestamp-query`, and lags one or two frames by design. The counters are
    /// always available: `mergeableDraws` counts the draw calls that could have
    /// joined the one before them, and `redundantTextureBinds` the texture binds
    /// that repeated the one before them.
    pub fn stats(&self) -> Result<js_sys::Object, JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        let entry = ctx.surfaces.get_mut(self.id).ok_or_else(|| gone("surface"))?;
        let s = entry.scene.stats();
        let out = js_sys::Object::new();
        let set = |key: &str, value: JsValue| {
            let _ = js_sys::Reflect::set(&out, &JsValue::from_str(key), &value);
        };
        set("players", s.players.into());
        set("prims", s.prims.into());
        set("drawCalls", s.draw_calls.into());
        set("uploadedBytes", (s.uploaded_bytes as f64).into());
        set("mergeableDraws", s.mergeable_draws.into());
        set("redundantTextureBinds", s.redundant_texture_binds.into());
        set("groupLayers", s.group_layers.into());
        if let Some(ns) = s.gpu_pass_time_ns {
            set("gpuPassTimeNs", (ns as f64).into());
        }
        Ok(out)
    }

    /// How many players draw into this canvas (diagnostic).
    #[wasm_bindgen(js_name = playerCount)]
    pub fn player_count(&self) -> usize {
        self.ctx.borrow_mut().surfaces.get_mut(self.id).map(|e| e.players.len()).unwrap_or(0)
    }

    /// Detach this canvas and release its swapchain, scene and players.
    ///
    /// Explicit because dropping the JS wrapper cannot do it: the surface lives
    /// in the shared context, not in this handle. Calling it twice, or calling
    /// anything else afterwards, is safe — the handle resolves to "destroyed".
    pub fn destroy(&self) {
        let ctx = &mut *self.ctx.borrow_mut();
        let WebContext { surfaces, renderer, encoded_textures, .. } = ctx;
        if let Some(entry) = surfaces.get_mut(self.id) {
            for player in entry.players.iter_mut() {
                for key in player.override_keys() {
                    renderer.forget_texture(key);
                    encoded_textures.remove(&key);
                }
            }
        }
        surfaces.remove(self.id);
    }
}

/// One character. Holds the playback tree and its placement in the
/// scene — and no GPU resource at all, which is what makes it cheap to have many.
#[wasm_bindgen]
pub struct SsPlayerWeb {
    ctx: Rc<RefCell<WebContext>>,
    surface: SlotId,
    id: SlotId,
    /// Set while a load holds this player outside the context — see
    /// [`SsPlayerWeb::with_player_detached`], which is the only thing that reads
    /// it. On the handle rather than in the slot because `createPlayer` is the
    /// only way to get one, so there is exactly one of these per player.
    loading: Cell<bool>,
}

/// Read one field off an options object. A missing object and a missing field
/// are the same thing here: the default.
fn field(options: Option<&js_sys::Object>, key: &str) -> JsValue {
    match options {
        Some(object) => js_sys::Reflect::get(object, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED),
        None => JsValue::UNDEFINED,
    }
}

fn number_field(options: Option<&js_sys::Object>, key: &str, default: f32) -> f32 {
    field(options, key).as_f64().map(|value| value as f32).unwrap_or(default)
}

fn set_number(out: &js_sys::Object, key: &str, value: f32) {
    let _ = js_sys::Reflect::set(out, &JsValue::from_str(key), &JsValue::from_f64(value as f64));
}

/// The options object [`SsPlayerWeb::fit_into`] takes, as a [`Placement`].
///
/// Unrecognised `fit` / `align` strings throw rather than falling back to the
/// default: a typo that silently centres is a bug the page cannot see, and the
/// message lists what is accepted.
fn read_placement(options: Option<&js_sys::Object>) -> Result<Placement, JsValue> {
    let fit = match field(options, "fit").as_string() {
        None => Fit::default(),
        Some(name) => match name.as_str() {
            "contain" => Fit::Contain,
            "cover" => Fit::Cover,
            "none" => Fit::None,
            other => return Err(js_error(format!("unknown fit {other:?}; expected \"contain\", \"cover\" or \"none\""))),
        },
    };
    let align = match field(options, "align").as_string() {
        None => Align::default(),
        Some(name) => match name.as_str() {
            "center" => Align::Center,
            "top" => Align::Top,
            "bottom" => Align::Bottom,
            "left" => Align::Left,
            "right" => Align::Right,
            "top-left" => Align::TopLeft,
            "top-right" => Align::TopRight,
            "bottom-left" => Align::BottomLeft,
            "bottom-right" => Align::BottomRight,
            other => {
                return Err(js_error(format!("unknown align {other:?}; expected \"center\", \"top\", \"bottom\", \"left\", \"right\", \"top-left\", \"top-right\", \"bottom-left\" or \"bottom-right\"")));
            }
        },
    };
    let frame = field(options, "frame").dyn_into::<js_sys::Object>().ok().map(|rect| {
        let rect = Some(&rect);
        Rect { x: number_field(rect, "x", 0.0), y: number_field(rect, "y", 0.0), width: number_field(rect, "width", 0.0), height: number_field(rect, "height", 0.0) }
    });
    Ok(Placement {
        fit,
        align,
        frame,
        offset: (number_field(options, "offsetX", 0.0), number_field(options, "offsetY", 0.0)),
        scale: number_field(options, "scale", 1.0),
        flip_x: field(options, "flipX").is_truthy(),
        flip_y: field(options, "flipY").is_truthy(),
        rotation: number_field(options, "rotation", 0.0),
    })
}

/// Run `body` on the player this handle names.
///
/// A macro rather than a helper method because the closure would have to borrow
/// the `RefCell` for the caller, and every one of these is a one-liner.
macro_rules! with_player {
    ($self:ident, |$player:ident| $body:expr) => {{
        let ctx = &mut *$self.ctx.borrow_mut();
        let entry = ctx.surfaces.get_mut($self.surface).ok_or_else(|| gone("surface"))?;
        let $player = entry.players.get_mut($self.id).ok_or_else(|| gone("player"))?;
        #[allow(clippy::let_and_return)]
        let out = $body;
        Ok(out)
    }};
}

/// The web half of [`AssetLoader`]: `fetch` for files, or the host's own reader
/// in its place, and `createImageBitmap` for images.
///
/// The counterpart of the filesystem loader behind `SSPlayer::load`, and the
/// reason the walk itself — both texture tables, deduplication by file,
/// transitive instance packs — is written once in [`SSPlayer::load_with`]
/// rather than twice. What differs is only
/// what a browser can do that a filesystem cannot, and the other way round.
///
/// Holds the context by `Rc` and takes its `RefMut` for a moment at a time,
/// never across an await: JS re-enters through rAF callbacks, and a borrow held
/// over a yield point would still be held when it does.
struct WebAssetLoader {
    ctx: Rc<RefCell<WebContext>>,
    /// The base the host gave us, which [`AssetLoader::set_base`] never moves.
    /// Every base is derived from *this*, so one loader survives several loads.
    /// `None` means "the document's URL".
    origin_url: Option<String>,
    /// What the pack's relative paths resolve against — the `.ssab`'s own URL.
    /// `None` falls back to the document's.
    base_url: Option<String>,
    /// The host's `SsAssetReader`, asked instead of `fetch` (see [`read_files`]).
    read: Option<js_sys::Function>,
}

impl WebAssetLoader {
    /// Rooted wherever the host said, or at the document when it said nothing.
    fn new(ctx: Rc<RefCell<WebContext>>, base_url: Option<String>, read: Option<js_sys::Function>) -> Self {
        Self { ctx, origin_url: base_url.clone(), base_url, read }
    }
}

impl AssetLoader for WebAssetLoader {
    fn reset_base(&mut self) {
        self.base_url.clone_from(&self.origin_url);
    }

    /// URL resolution **is** the answer here, the way `Path::parent` is on the
    /// filesystem face: a base that names a file has its last segment
    /// replaced, so keeping the `.ssab`'s own URL as the base is what makes
    /// `atlas.png` next to it resolve correctly — and what makes `../` and a
    /// query string behave the way every other URL on the page does.
    ///
    /// Resolved against `origin_url` — what the host gave us — and not against the
    /// base a previous load left behind, so this is idempotent and a reused loader
    /// does not walk `assets/assets/` deeper on every call. Stored absolute,
    /// because `URL(relative, base)` needs an absolute base and a host may well
    /// have passed `assets/overall/`.
    fn set_base(&mut self, src: &str) {
        match absolute_url(src, self.origin_url.as_deref()) {
            Some(url) => self.base_url = Some(url),
            None => self.warn(&format!("{src}: cannot be resolved to a URL; the pack's siblings will be looked for against the document")),
        }
    }

    /// One `fetch` per path, settled together: this is the face where overlapping
    /// the waiting is the difference between one round trip and N.
    async fn read(&mut self, paths: &[String]) -> Vec<Option<Vec<u8>>> {
        let fetched = match &self.read {
            Some(read) => read_files(read, paths, self.base_url.as_deref()).await,
            None => fetch_files(paths, self.base_url.as_deref()).await,
        };
        paths.iter().map(|path| fetched.get(path).map(|bytes| bytes.to_vec())).collect()
    }

    /// The URL `path` resolves to, hashed — the same resolution `read` performs,
    /// so two packs fetched from two directories that both name `spritemap1.png`
    /// are two images and the sibling packs of one project are one.
    fn texture_key(&self, path: &str, cellmap_hash: u32) -> u32 {
        match absolute_url(path, self.base_url.as_deref()) {
            Some(url) => ssruntime::fnv1a_hash_str(&url),
            // Unresolvable: `read` will fail too and the atlas be reported
            // missing. Keying it as the slot keeps that path unchanged.
            None => cellmap_hash,
        }
    }

    async fn supply_texture(&mut self, key: u32, encoded: &[u8]) {
        if let Err(e) = upload_encoded(&self.ctx, key, Rc::from(encoded)).await {
            self.warn(&format!("the image for {key:#010x} is not uploaded: {e:?}"));
        }
    }

    /// What the renderer holds. `key` names the image rather than a slot inside
    /// one pack, so a second project's `spritemap1` is not mistaken for the
    /// first's.
    fn has_texture(&self, key: u32) -> bool {
        self.ctx.borrow().renderer.texture_size(key).is_some()
    }

    fn warn(&self, message: &str) {
        warn(&format!("[ssplayer-wgpu] {message}"));
    }
}

impl SsPlayerWeb {
    /// Parse `bytes` and register the pack, selecting it when `select`.
    ///
    /// A pack keeps the name the exporter wrote unless the caller overrides it,
    /// because that is the name external instance parts are resolved against
    /// (`ref_anime_pack`) and the exporter writes the same string on
    /// both sides. An override is a promise that the caller knows better.
    fn register(&self, bytes: &[u8], pack: Option<String>, select: bool) -> Result<SSPack, JsValue> {
        let pack = match pack.as_deref() {
            Some(name) => SSPack::load_named(name, bytes),
            None => SSPack::load(bytes),
        }
        .map_err(js_err)?;
        // Annotated because the macro's `Ok(out)` leaves the error type to the
        // caller, and here the value is discarded rather than returned.
        let registered: Result<(), JsValue> = with_player!(self, |p| if select { p.set_pack(&pack) } else { p.add_pack(&pack) });
        registered?;
        Ok(pack)
    }

    /// Run `body` on this handle's player, **outside** the context's `RefCell`.
    ///
    /// [`SSPlayer::load_with`] holds `&mut SSPlayer` across its awaits, and on this
    /// face the player lives inside the one cell everything else borrows — so it
    /// is lifted out for the duration and put back after. The slot keeps a
    /// [stand-in](SSPlayer::stand_in) meanwhile, which has no animation and draws
    /// nothing. It answers with the player's settings, and what the page sets on
    /// it goes to the loaded player.
    ///
    /// If the handle is destroyed while the load is in flight, the finished
    /// player is dropped rather than written back over its successor — the same
    /// rule the generation-tagged slots exist for.
    ///
    /// **One at a time**, which is what [`SsPlayerWeb::ensure_idle`] enforces: a
    /// second load would detach the blank placeholder the first one left, walk
    /// *that*, and write it back over the finished player — so whichever settled
    /// last would win, taking the other one's pack, atlases and transform with
    /// it. A host that starts a load without awaiting the previous one is told
    /// so rather than losing one of them quietly.
    async fn with_player_detached<F, Fut, T>(&self, body: F) -> Result<T, JsValue>
    where
        F: FnOnce(SSPlayer) -> Fut,
        Fut: core::future::Future<Output = (SSPlayer, T)>,
    {
        let taken = {
            self.ensure_idle()?;
            let ctx = &mut *self.ctx.borrow_mut();
            let entry = ctx.surfaces.get_mut(self.surface).ok_or_else(|| gone("surface"))?;
            let slot = entry.players.get_mut(self.id).ok_or_else(|| gone("player"))?;
            self.loading.set(true);
            let stand_in = slot.stand_in();
            core::mem::replace(slot, stand_in)
        };

        let (mut player, out) = body(taken).await;
        self.loading.set(false);

        let ctx = &mut *self.ctx.borrow_mut();
        if let Some(entry) = ctx.surfaces.get_mut(self.surface)
            && let Some(slot) = entry.players.get_mut(self.id)
        {
            player.take_settings(core::mem::take(slot));
            *slot = player;
        }
        Ok(out)
    }

    /// Refuse a call that would register or load into the placeholder another
    /// load has left in this player's slot.
    ///
    /// Checked before the registration `loadSsab` / `addSsab` do as well as in
    /// [`SsPlayerWeb::with_player_detached`], because a pack registered into that
    /// placeholder goes the same way the placeholder does.
    fn ensure_idle(&self) -> Result<(), JsValue> {
        if self.loading.get() {
            return Err(js_error("this player is already loading; await that promise before starting another load on it"));
        }
        Ok(())
    }
}

#[wasm_bindgen]
impl SsPlayerWeb {
    /// Register + select a `.ssab`, **and load the textures it needs**.
    ///
    /// It loads the pack's textures before returning and leaves `setAnimation` a
    /// pure selection. Texture loading belongs to initialisation, not to
    /// animation selection: switching motions is a frequent, synchronous
    /// operation that must not carry a `Promise`, so
    /// [`SsPlayerWeb::set_animation`] stays synchronous.
    ///
    /// This is async because `fetch` and `createImageBitmap` are. **That is the
    /// one place the asynchrony appears.**
    ///
    /// * `pack` names the pack for external instance references (`ref_anime_pack`).
    /// Pass `null`/`undefined` — the usual case — to use the name the exporter
    /// wrote into the `.ssab`, which is the name those references
    /// are resolved against. A name of your own overrides it, and then any
    /// external instance reference to this pack stops resolving.
    /// * `baseUrl` is where the `.ssab` came from; reference-mode atlas paths are
    /// relative to it. Defaults to the document's URL. Embedded packs ignore it.
    /// * `read` answers in place of `fetch`, as it does for [`SsPlayerWeb::load`].
    ///
    /// An atlas the renderer already has is left alone ("registered wins"), so
    /// N players of one pack load it once between them. An atlas
    /// that cannot be fetched or decoded is reported on the console and skipped,
    /// as in `_load_external_ssabs`' `ERR_PRINT` and `PackResolver`'s
    /// `console.warn`: one missing image should not cost you the character.
    #[wasm_bindgen(js_name = loadSsab)]
    pub async fn load_ssab(
        &self,
        bytes: Vec<u8>,
        // Spelled out because a typed trailing parameter costs the ones before it
        // their `?` in the generated `.d.ts`.
        #[wasm_bindgen(unchecked_optional_param_type = "string | null")] pack: Option<String>,
        #[wasm_bindgen(js_name = "baseUrl", unchecked_optional_param_type = "string | null")] base_url: Option<String>,
        #[wasm_bindgen(unchecked_optional_param_type = "SsAssetReader | null")] read: Option<js_sys::Function>,
    ) -> Result<(), JsValue> {
        self.ensure_idle()?;
        let registered = self.register(&bytes, pack, true)?;
        let mut loader = WebAssetLoader::new(Rc::clone(&self.ctx), base_url, read);
        let name = registered.name().to_string();
        self.with_player_detached(|mut player| async move {
            // The pack is registered; only the assets around it are left, so the
            // walk starts from what is already loaded rather than re-reading it.
            // There is no `src` to re-root on — the bytes came from the host — so
            // `baseUrl` is the base, exactly as documented.
            player.load_assets(&mut loader, &name).await;
            (player, ())
        })
        .await
    }

    /// Fetch a `.ssab` **and everything it needs**, then select it.
    ///
    /// The shortest form: a URL is the one input that answers both questions a pack raises — what the
    /// bytes are, and what its sibling files resolve against. `src` may be
    /// absolute or relative (resolved against the document, like any URL a page
    /// uses), and the pack keeps the name the exporter gave it.
    ///
    /// This is [`SSPlayer::load_with`] with the browser's loader plugged in — the
    /// same walk a native host's `SSPlayer::load` makes. Use [`SsPlayerWeb::load_ssab`] when the bytes have
    /// no URL at all — a bundler's import — and pass `baseUrl` if that pack
    /// still has siblings to find.
    ///
    /// `read` stands in for `fetch` when the files are not on a server: a
    /// dropped folder, an archive the page unpacked. It is handed each file's
    /// absolute URL — `src` resolved against the document, everything after it
    /// resolved against `src` — and answers an `ArrayBuffer`, a `Uint8Array` or a
    /// `Blob`, or `null` for a file it does not have. So a page that files a
    /// dropped folder under URLs of its own choosing gets the whole walk:
    ///
    /// ```js
    /// const base = new URL('dropped/1/', location.href);
    /// const files = new Map(dropped.map((f) => [new URL(f.path, base).href, f.file]));
    /// await player.load(new URL('Ringo/Ringo.ssab', base).href, (url) => files.get(url));
    /// ```
    ///
    /// The atlases are keyed by those URLs, as fetched ones are, so a second
    /// folder needs a base of its own: under the same one, an atlas that shares
    /// a name with the first folder's is taken as already loaded.
    ///
    /// **One load at a time per player.** Starting a second before the first has
    /// settled is rejected, because the two would otherwise race for the slot the
    /// player was lifted out of and one of them would be lost — `await` the
    /// promise, or chain the calls. Two *different* players load concurrently as
    /// usual, and share whatever atlases they have in common.
    pub async fn load(&self, src: &str, #[wasm_bindgen(unchecked_optional_param_type = "SsAssetReader | null")] read: Option<js_sys::Function>) -> Result<(), JsValue> {
        // No base of our own: `src` is page-relative like any other URL here, so
        // the document resolves it. The walk then hands `src` to `set_base` — after
        // it has been read, never before — and the `.ssab`'s own URL becomes what
        // its siblings resolve against. Setting it here instead would resolve
        // `src` against itself and fetch `assets/assets/Basic.ssab`.
        let mut loader = WebAssetLoader::new(Rc::clone(&self.ctx), None, read);
        let label = src.to_owned();
        let src = src.to_owned();
        self.with_player_detached(|mut player| async move {
            let out = player.load_with(&mut loader, &src).await;
            (player, out)
        })
        .await?
        .map_err(|e| js_error(format!("{label}: {e}")))
    }

    /// [`SsPlayerWeb::load_ssab`] without changing what plays: registers an
    /// additional pack for external instance references, and loads its assets
    /// too — a sub-animation's cells come out of its own pack's atlases.
    ///
    /// Rarely needed, since [`SsPlayerWeb::load`] resolves those references
    /// itself; it is for packs that are not URL-addressable.
    #[wasm_bindgen(js_name = addSsab)]
    pub async fn add_ssab(
        &self,
        bytes: Vec<u8>,
        // Spelled out because a typed trailing parameter costs the ones before it
        // their `?` in the generated `.d.ts`.
        #[wasm_bindgen(unchecked_optional_param_type = "string | null")] pack: Option<String>,
        #[wasm_bindgen(js_name = "baseUrl", unchecked_optional_param_type = "string | null")] base_url: Option<String>,
        #[wasm_bindgen(unchecked_optional_param_type = "SsAssetReader | null")] read: Option<js_sys::Function>,
    ) -> Result<(), JsValue> {
        self.ensure_idle()?;
        let registered = self.register(&bytes, pack, false)?;
        let mut loader = WebAssetLoader::new(Rc::clone(&self.ctx), base_url, read);
        let name = registered.name().to_string();
        self.with_player_detached(|mut player| async move {
            player.load_assets(&mut loader, &name).await;
            (player, ())
        })
        .await
    }

    /// The animation names in the loaded pack.
    #[wasm_bindgen(js_name = animationNames)]
    pub fn animation_names(&self) -> Result<Vec<String>, JsValue> {
        with_player!(self, |p| p.animation_names().unwrap_or_default())
    }

    /// The animation currently set up, or `undefined` before the first
    /// `setAnimation` and again after a load replaced the pack.
    #[wasm_bindgen(js_name = currentAnimation)]
    pub fn current_animation(&self) -> Result<Option<String>, JsValue> {
        with_player!(self, |p| p.current_animation().map(str::to_owned))
    }

    /// The atlases a registered pack asks for, as `{ key, path, embedded }[]`
    /// in pack order. `pack` undefined selects the main pack.
    ///
    /// The counterpart of [`SsContextWeb::add_texture`]: only the `.ssab` knows where its atlases were exported to, so a page
    /// showing a reference-mode pack fetches `new URL(path, ssabUrl)` for every
    /// entry whose `embedded` is false and registers the pixels by **`key`**.
    /// Embedded entries need no fetch — they arrive with the pack.
    ///
    /// `key` is what the renderer is keyed by, not the slot the pack names the
    /// atlas by. The two differ whenever two packs could name one atlas alike,
    /// which a tool naming every project's atlas `spritemap1.png` does —
    /// registering by the slot is how a page ends up drawing another project's
    /// atlas, which is why the slot is not handed out here.
    #[wasm_bindgen(js_name = textureRefs)]
    pub fn texture_refs(&self, pack: Option<String>) -> Result<js_sys::Array, JsValue> {
        with_player!(self, |p| {
            let out = js_sys::Array::new();
            for texture in p.textures(pack.as_deref()).unwrap_or_default() {
                let entry = js_sys::Object::new();
                let set = |key: &str, value: JsValue| {
                    let _ = js_sys::Reflect::set(&entry, &JsValue::from_str(key), &value);
                };
                set("key", p.texture_key(pack.as_deref(), texture.slot).into());
                set("path", texture.path.as_str().into());
                set("embedded", texture.embedded.into());
                out.push(&entry);
            }
            out
        })
    }

    /// The atlases a registered pack **carries**, as `{ key, bytes }[]` — the
    /// encoded images, not pixels. Empty for a reference-mode pack.
    /// `pack` undefined selects the main pack.
    ///
    /// The embedded half of texture supply, and the counterpart of
    /// [`SsPlayerWeb::texture_refs`]: there is nothing to fetch, but there is
    /// still something to decode, and on this face the decoder is the browser.
    /// Hand each entry to [`SsContextWeb::add_texture_from_bytes`].
    ///
    /// It is what lets this face support embedded packs without carrying an image
    /// decoder into the bundle.
    #[wasm_bindgen(js_name = embeddedTextures)]
    pub fn embedded_textures(&self, pack: Option<String>) -> Result<js_sys::Array, JsValue> {
        with_player!(self, |p| {
            let out = js_sys::Array::new();
            for image in p.embedded_images(pack.as_deref()).unwrap_or_default() {
                let entry = js_sys::Object::new();
                let set = |key: &str, value: JsValue| {
                    let _ = js_sys::Reflect::set(&entry, &JsValue::from_str(key), &value);
                };
                set("key", p.texture_key(pack.as_deref(), image.slot).into());
                set("bytes", js_sys::Uint8Array::from(image.bytes).into());
                out.push(&entry);
            }
            out
        })
    }

    /// What the last load could not get, as `{ kind, name, slot }[]`.
    /// Empty means everything the packs asked for arrived.
    ///
    /// `load` rejects only when the `.ssab` itself is unreadable — one missing
    /// atlas must not cost you the character — so this is how a page tells a
    /// complete load from one that played anyway. `kind` is `"texture"` (its
    /// parts draw as white silhouettes) or `"pack"` (its parts do not appear).
    #[wasm_bindgen(js_name = missingAssets)]
    pub fn missing_assets(&self) -> Result<js_sys::Array, JsValue> {
        with_player!(self, |p| {
            let out = js_sys::Array::new();
            for missing in p.missing_assets() {
                let entry = js_sys::Object::new();
                let set = |key: &str, value: JsValue| {
                    let _ = js_sys::Reflect::set(&entry, &JsValue::from_str(key), &value);
                };
                set(
                    "kind",
                    JsValue::from_str(match missing.kind {
                        MissingKind::Texture => "texture",
                        MissingKind::Pack => "pack",
                    }),
                );
                set("name", missing.name.as_str().into());
                set("slot", missing.slot.into());
                out.push(&entry);
            }
            out
        })
    }

    // --- Runtime texture replacement ---------------------------
    //
    // Swap the texture a cellmap binds, from the page rather than the authoring
    // data — costume changes, dynamic expressions.
    // Per player: the redirect lives in this
    // player's atlas-key table, so another player of the same pack is unaffected,
    // and an instance child (its own pack) does not inherit it.
    //
    // The replacement is registered in the page's one shared renderer under a
    // private key and this player's cellmap is pointed at it — the same
    // `set_texture`/`copyExternalImageToTexture` path `addTextureFromBitmap` uses,
    // so device loss is the page's to repair (re-apply the override), exactly as
    // for a page-supplied atlas.

    /// Every replaceable name in a pack — cellmap names and TextureChange targets
    /// both, the namespace [`SsPlayerWeb::set_cellmap_texture`] takes. `pack` null
    /// selects the main pack.
    #[wasm_bindgen(js_name = replaceableCellmapNames)]
    pub fn replaceable_cellmap_names(&self, pack: Option<String>) -> Result<Vec<String>, JsValue> {
        with_player!(self, |p| p.replaceable_cellmap_names(pack.as_deref()).unwrap_or_default())
    }

    /// Replace the texture a cellmap binds, from a premultiplied `ImageBitmap` the
    /// page decoded (`createImageBitmap(blob, { premultiplyAlpha: 'premultiply' })`).
    ///
    /// `pack` null selects the main pack. `name` is one of
    /// [`SsPlayerWeb::replaceable_cellmap_names`]. The replacement should match the
    /// original atlas's size and cell layout — the runtime's UVs stay in the
    /// original cellmap's pixel space. Rejects when the player is unbound, for a
    /// pack or name it cannot replace, and for a bitmap the device cannot hold —
    /// past its `max_texture_dimension_2d`, or closed — leaving the cellmap as it
    /// was.
    #[wasm_bindgen(js_name = setCellmapTexture)]
    pub fn set_cellmap_texture(&self, pack: Option<String>, name: &str, bitmap: &web_sys::ImageBitmap) -> Result<(), JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        if let Some(why) = texture_extent_error(&ctx.device, (bitmap.width(), bitmap.height())) {
            return Err(js_error(format!("{name}: {why} (a closed ImageBitmap reports 0x0)")));
        }
        let key = {
            let entry = ctx.surfaces.get_mut(self.surface).ok_or_else(|| gone("surface"))?;
            let player = entry.players.get_mut(self.id).ok_or_else(|| gone("player"))?;
            player.override_cellmap_texture_key(pack.as_deref(), name).ok_or_else(|| unreplaceable(player, pack.as_deref(), name))?
        };
        ctx.set_texture_from_bitmap(key, bitmap)
    }

    /// [`SsPlayerWeb::set_cellmap_texture`] from **encoded image bytes** (PNG); the
    /// library runs them through `createImageBitmap`. Decoded before anything
    /// changes, so a bad image leaves the cellmap as it was.
    #[wasm_bindgen(js_name = setCellmapTextureFromBytes)]
    pub async fn set_cellmap_texture_from_bytes(&self, pack: Option<String>, name: String, bytes: Vec<u8>) -> Result<(), JsValue> {
        // Decoded first — and off any RefCell borrow, since `createImageBitmap` is
        // a yield point JS re-enters through.
        let bitmap = decode_image(&bytes).await?;
        let supplied = self.supply_cellmap_bitmap(pack.as_deref(), &name, &bitmap);
        // Closed on every path: a decoded atlas is megabytes the page cannot free.
        bitmap.close();
        supplied
    }

    /// The synchronous half of [`SsPlayerWeb::set_cellmap_texture_from_bytes`],
    /// split out so the bitmap is closed whichever way it returns.
    fn supply_cellmap_bitmap(&self, pack: Option<&str>, name: &str, bitmap: &web_sys::ImageBitmap) -> Result<(), JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        if let Some(why) = texture_extent_error(&ctx.device, (bitmap.width(), bitmap.height())) {
            return Err(js_error(format!("{name}: {why}")));
        }
        let key = {
            let entry = ctx.surfaces.get_mut(self.surface).ok_or_else(|| gone("surface"))?;
            let player = entry.players.get_mut(self.id).ok_or_else(|| gone("player"))?;
            player.override_cellmap_texture_key(pack, name).ok_or_else(|| unreplaceable(player, pack, name))?
        };
        ctx.set_texture_from_bitmap(key, bitmap)
    }

    /// Undo a runtime override: point the cellmap back at its original atlas and
    /// drop the replacement from the renderer. A no-op if it was not overridden;
    /// rejects a pack or name the player cannot replace.
    #[wasm_bindgen(js_name = restoreCellmapTexture)]
    pub fn restore_cellmap_texture(&self, pack: Option<String>, name: &str) -> Result<(), JsValue> {
        let ctx = &mut *self.ctx.borrow_mut();
        let freed = {
            let entry = ctx.surfaces.get_mut(self.surface).ok_or_else(|| gone("surface"))?;
            let player = entry.players.get_mut(self.id).ok_or_else(|| gone("player"))?;
            // A live override is restorable even after a load dropped its pack.
            if !player.can_replace(pack.as_deref(), name) && !player.is_cellmap_overridden(pack.as_deref(), name) {
                return Err(unreplaceable(player, pack.as_deref(), name));
            }
            player.restore_cellmap_texture(pack.as_deref(), name)
        };
        if let Some(key) = freed {
            ctx.renderer.forget_texture(key);
            ctx.encoded_textures.remove(&key);
        }
        Ok(())
    }

    /// Whether a cellmap currently carries a runtime override. `pack` null selects
    /// the main pack.
    #[wasm_bindgen(js_name = isCellmapOverridden)]
    pub fn is_cellmap_overridden(&self, pack: Option<String>, name: &str) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_cellmap_overridden(pack.as_deref(), name))
    }

    /// Select an animation: builds the instance tree, and the only call here that
    /// allocates. Starting playback is [`SsPlayerWeb::play`], a separate call.
    #[wasm_bindgen(js_name = setAnimation)]
    pub fn set_animation(&self, name: &str) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_animation(name).map_err(|e| js_error(format!("{name}: {e}")))?)
    }

    /// Start from the head of the section, re-arming the loop count. Not a
    /// resume: it rewinds. Use [`SsPlayerWeb::resume`] to lift a hold.
    pub fn play(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.play())
    }

    /// `play()` from `startFrame` rather than the head of the section.
    #[wasm_bindgen(js_name = playFrom)]
    pub fn play_from(&self, #[wasm_bindgen(js_name = "startFrame")] start_frame: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.play_from(start_frame))
    }

    /// Hold the current frame. Idempotent, and ignored while nothing is playing.
    pub fn pause(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.pause())
    }

    /// Lift a [`SsPlayerWeb::pause`], carrying on from the same frame.
    /// Idempotent, and a no-op on a stopped animation.
    pub fn resume(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.resume())
    }

    /// Stop playback. The playhead stays where it stands; nothing rewinds.
    pub fn stop(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.stop())
    }

    /// Playback rate multiplier (1.0 = as authored).
    #[wasm_bindgen(js_name = setSpeedScale)]
    pub fn set_speed_scale(&self, speed: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_speed_scale(speed))
    }

    /// The speed in effect: `0` for a speed that was set to zero or below,
    /// since that is the stop it became.
    #[wasm_bindgen(js_name = speedScale)]
    pub fn speed_scale(&self) -> Result<f32, JsValue> {
        with_player!(self, |p| p.speed_scale())
    }

    /// Whether this player is currently advancing.
    #[wasm_bindgen(js_name = isPlaying)]
    pub fn is_playing(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_playing())
    }

    /// Held in place rather than stopped: `isPlaying` stays true.
    #[wasm_bindgen(js_name = isPausing)]
    pub fn is_pausing(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_pausing())
    }

    /// Which way the playhead is actually travelling — not the heading
    /// `setPlaybackDirection` configured, which `playbackDirection` reports.
    /// Under ping-pong the return leg runs backward while that still reads
    /// forward. Gate audio on this: SpriteStudio has no reverse audio.
    #[wasm_bindgen(js_name = isPlayingForward)]
    pub fn is_playing_forward(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_playing_forward())
    }

    /// Every configured loop has played. Sticky, and never true under an
    /// infinite loop.
    #[wasm_bindgen(js_name = isFinished)]
    pub fn is_finished(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_finished())
    }

    /// Jump to `frame`. Fractional values are honoured.
    pub fn seek(&self, frame: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.seek(frame))
    }

    /// Current playhead position, fractional.
    #[wasm_bindgen(js_name = frameNo)]
    pub fn frame_no(&self) -> Result<f32, JsValue> {
        with_player!(self, |p| p.frame_no())
    }

    /// First frame of the range being played. Follows `setAnimationSection`.
    #[wasm_bindgen(js_name = startFrame)]
    pub fn start_frame(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.start_frame())
    }

    /// Last frame of the range being played.
    #[wasm_bindgen(js_name = endFrame)]
    pub fn end_frame(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.end_frame())
    }

    /// Length of that range, both ends inclusive — feed it to a scrubber.
    #[wasm_bindgen(js_name = totalFrames)]
    pub fn total_frames(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.total_frames())
    }

    /// `count` cycles then stop; `-1` (or `0`) loops forever. Under ping-pong
    /// one cycle is a full round trip.
    #[wasm_bindgen(js_name = setLoopCount)]
    pub fn set_loop_count(&self, count: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_loop_count(count))
    }

    /// The configured loop count — before an animation is set up, the one
    /// `setLoopCount` is holding for it, or 0 when none was set.
    #[wasm_bindgen(js_name = loopCount)]
    pub fn loop_count(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.loop_count())
    }

    /// How many cycles of the loop count are left; 0 with no animation.
    #[wasm_bindgen(js_name = remainingLoops)]
    pub fn remaining_loops(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.remaining_loops())
    }

    /// Override the advance rate in fps. Prefer `setSpeedScale`, which scales
    /// playback without replacing the authored rate.
    #[wasm_bindgen(js_name = setFrameRate)]
    pub fn set_frame_rate(&self, fps: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_frame_rate(fps))
    }

    /// The rate the animation advances at.
    #[wasm_bindgen(js_name = frameRate)]
    pub fn frame_rate(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.frame_rate())
    }

    /// Restrict playback to `start..=end` of the current animation. Call it
    /// *after* `setAnimation`, which rebuilds the tree and takes the section
    /// with it. Throws, changing nothing, on an end before the start when both
    /// are inside the animation; an end outside it is the animation's edge.
    #[wasm_bindgen(js_name = setAnimationSection)]
    pub fn set_animation_section(&self, start: i32, end: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_animation_section(start, end).map_err(|e| js_error(format!("setAnimationSection({start}, {end}): {e}")))?)
    }

    /// `direction`: 0 forward, 1 backward. `style`: 0 normal, 1 ping-pong.
    /// Set as a pair — pass the current value for whichever you are not
    /// changing.
    #[wasm_bindgen(js_name = setPlaybackDirection)]
    pub fn set_playback_direction(&self, direction: i32, style: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_playback_direction(PlaybackDirection::from_wire(direction), PlaybackStyle::from_wire(style)))
    }

    /// 0 forward, 1 backward.
    #[wasm_bindgen(js_name = playbackDirection)]
    pub fn playback_direction(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.playback_direction().as_wire())
    }

    /// 0 normal, 1 ping-pong.
    #[wasm_bindgen(js_name = playbackStyle)]
    pub fn playback_style(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.playback_style().as_wire())
    }

    /// On (the default) draws between authored frames; off floors the frame that
    /// is drawn, pinning playback to whole ones.
    ///
    /// The playhead keeps its fraction either way (`frameNo` reports it
    /// unrounded), and so does the stepping of instance and effect children.
    /// This affects only what is drawn.
    #[wasm_bindgen(js_name = setSubFrameEnabled)]
    pub fn set_sub_frame_enabled(&self, enabled: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_sub_frame_enabled(enabled))
    }

    /// See `setSubFrameEnabled`.
    #[wasm_bindgen(js_name = subFrameEnabled)]
    pub fn sub_frame_enabled(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.sub_frame_enabled())
    }

    /// On (the default) keeps playback on the wall clock by dropping frames;
    /// off never skips a frame, and falls behind the clock instead when `frame()`
    /// calls cannot keep up.
    #[wasm_bindgen(js_name = setFrameSkipEnabled)]
    pub fn set_frame_skip_enabled(&self, skip: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_frame_skip_enabled(skip))
    }

    /// See `setFrameSkipEnabled`.
    #[wasm_bindgen(js_name = frameSkipEnabled)]
    pub fn frame_skip_enabled(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.frame_skip_enabled())
    }

    // --- Per-part overrides ---
    //
    // Indices address the root animation and are stable within one pack, so
    // resolve a name once with `findPartIndex` and keep the index. Overrides do
    // not reach inside an instance part — its child runs as its own context.
    // Call them only after `setAnimation`, which is what sizes the runtime's
    // override table and clears everything but a permanent override.

    /// Resolve a part name to its index in the current animation, or `-1` when
    /// the name is unknown or no animation is set up.
    #[wasm_bindgen(js_name = findPartIndex)]
    pub fn find_part_index(&self, name: &str) -> Result<i32, JsValue> {
        with_player!(self, |p| p.find_part_index(name).map(|i| i as i32).unwrap_or(-1))
    }

    /// Force-hide a part (`hide` = true) or revert it to the animation.
    /// `cascade` propagates a force-hide to the part's descendants — a keyframe
    /// hide never cascades, so this is the only way to hide a sub-tree.
    #[wasm_bindgen(js_name = setPartVisibilityOverrideByIndex)]
    pub fn set_part_visibility_override_by_index(&self, part: u32, hide: bool, cascade: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_part_visibility_override_by_index(part, hide, cascade).map_err(js_err)?)
    }

    /// Revert a part to the animation's own visibility.
    #[wasm_bindgen(js_name = clearPartVisibilityOverrideByIndex)]
    pub fn clear_part_visibility_override_by_index(&self, part: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_visibility_override_by_index(part).map_err(js_err)?)
    }

    /// Override a part's colour. `blendOp`: 0 mix, 1 mul, 2 add, 3 sub.
    /// `rgba` is packed `0xRRGGBBAA` in the authored 8-bit sRGB space — do not
    /// pre-multiply it. `priority`: 0 until the next keyframe, 1 until the next
    /// animation, 2 permanent. Normal parts only.
    #[wasm_bindgen(js_name = setPartColorOverrideByIndex)]
    pub fn set_part_color_override_by_index(&self, part: u32, rgba: u32, #[wasm_bindgen(js_name = "blendOp")] blend_op: u8, priority: u8) -> Result<(), JsValue> {
        let blend_op = BlendOp::from_wire(blend_op).ok_or_else(|| js_error("blendOp must be 0..=3"))?;
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        with_player!(self, |p| p.set_part_color_override_by_index(part, rgba, blend_op, priority).map_err(js_err)?)
    }

    /// Four-corner colour override, for a gradient. `corners` is 16 bytes in the
    /// runtime's order — left-top, right-top, left-bottom, right-bottom, each
    /// `[r, g, b, a]`. Otherwise as `setPartColorOverride`.
    #[wasm_bindgen(js_name = setPartColorOverrideCornersByIndex)]
    pub fn set_part_color_override_corners_by_index(&self, part: u32, corners: &[u8], #[wasm_bindgen(js_name = "blendOp")] blend_op: u8, priority: u8) -> Result<(), JsValue> {
        let blend_op = BlendOp::from_wire(blend_op).ok_or_else(|| js_error("blendOp must be 0..=3"))?;
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        if corners.len() != 16 {
            return Err(js_error("corners must be 16 bytes (4 corners x RGBA)"));
        }
        let mut rgba = [[0u8; 4]; 4];
        rgba.copy_from_slice(corners.as_chunks::<4>().0);
        with_player!(self, |p| p.set_part_color_override_corners_by_index(part, rgba, blend_op, priority).map_err(js_err)?)
    }

    /// Revert a part to the animation's own colour.
    #[wasm_bindgen(js_name = clearPartColorOverrideByIndex)]
    pub fn clear_part_color_override_by_index(&self, part: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_color_override_by_index(part).map_err(js_err)?)
    }

    /// Make a part draw a different cell. `cellmapName` is written without the
    /// `.ssce` extension. Normal and Mask parts only; throws when the cell
    /// cannot be resolved against the loaded pack.
    #[wasm_bindgen(js_name = setPartCellOverrideByIndex)]
    pub fn set_part_cell_override_by_index(&self, part: u32, #[wasm_bindgen(js_name = "cellmapName")] cellmap_name: &str, #[wasm_bindgen(js_name = "cellName")] cell_name: &str, priority: u8) -> Result<(), JsValue> {
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        with_player!(self, |p| p.set_part_cell_override_by_index(part, cellmap_name, cell_name, priority).map_err(js_err)?)
    }

    /// Revert a part to the animation's own cell.
    #[wasm_bindgen(js_name = clearPartCellOverrideByIndex)]
    pub fn clear_part_cell_override_by_index(&self, part: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_cell_override_by_index(part).map_err(js_err)?)
    }

    // --- overrides, by part name ---
    //
    // The unsuffixed form takes a NAME; `ByIndex` is the optimisation for a
    // caller that cached one. wasm-bindgen
    // cannot express a `string | number` union, so the two are separate methods
    // here rather than one overload as in the browser Players.

    /// Force-hide a part by name, or revert it to the animation.
    #[wasm_bindgen(js_name = setPartVisibilityOverride)]
    pub fn set_part_visibility_override(&self, part: &str, hide: bool, cascade: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_part_visibility_override(part, hide, cascade).map_err(js_err)?)
    }

    /// Revert a part to the animation's own visibility, by name.
    #[wasm_bindgen(js_name = clearPartVisibilityOverride)]
    pub fn clear_part_visibility_override(&self, part: &str) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_visibility_override(part).map_err(js_err)?)
    }

    /// Override a part's colour by name. Arguments as `setPartColorOverrideByIndex`.
    #[wasm_bindgen(js_name = setPartColorOverride)]
    pub fn set_part_color_override(&self, part: &str, rgba: u32, #[wasm_bindgen(js_name = "blendOp")] blend_op: u8, priority: u8) -> Result<(), JsValue> {
        let blend_op = BlendOp::from_wire(blend_op).ok_or_else(|| js_error("blendOp must be 0..=3"))?;
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        with_player!(self, |p| p.set_part_color_override(part, rgba, blend_op, priority).map_err(js_err)?)
    }

    /// Four-corner colour override by name. Arguments as the `ByIndex` sibling.
    #[wasm_bindgen(js_name = setPartColorOverrideCorners)]
    pub fn set_part_color_override_corners(&self, part: &str, corners: &[u8], #[wasm_bindgen(js_name = "blendOp")] blend_op: u8, priority: u8) -> Result<(), JsValue> {
        let blend_op = BlendOp::from_wire(blend_op).ok_or_else(|| js_error("blendOp must be 0..=3"))?;
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        if corners.len() != 16 {
            return Err(js_error("corners must be 16 bytes (4 corners x RGBA)"));
        }
        let mut rgba = [[0u8; 4]; 4];
        rgba.copy_from_slice(corners.as_chunks::<4>().0);
        with_player!(self, |p| p.set_part_color_override_corners(part, rgba, blend_op, priority).map_err(js_err)?)
    }

    /// Revert a part to the animation's own colour, by name.
    #[wasm_bindgen(js_name = clearPartColorOverride)]
    pub fn clear_part_color_override(&self, part: &str) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_color_override(part).map_err(js_err)?)
    }

    /// Make a part draw a different cell, by name.
    #[wasm_bindgen(js_name = setPartCellOverride)]
    pub fn set_part_cell_override(&self, part: &str, #[wasm_bindgen(js_name = "cellmapName")] cellmap_name: &str, #[wasm_bindgen(js_name = "cellName")] cell_name: &str, priority: u8) -> Result<(), JsValue> {
        let priority = OverridePriority::from_wire(priority).ok_or_else(|| js_error("priority must be 0..=2"))?;
        with_player!(self, |p| p.set_part_cell_override(part, cellmap_name, cell_name, priority).map_err(js_err)?)
    }

    /// Revert a part to the animation's own cell, by name.
    #[wasm_bindgen(js_name = clearPartCellOverride)]
    pub fn clear_part_cell_override(&self, part: &str) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_part_cell_override(part).map_err(js_err)?)
    }

    /// A part's current-frame transform by name, as the six affine terms, or an
    /// empty array when the name is unknown.
    #[wasm_bindgen(js_name = partTransform)]
    pub fn part_transform(&self, part: &str) -> Result<Vec<f32>, JsValue> {
        with_player!(self, |p| p.part_transform(part).map(|m| m.to_vec()).unwrap_or_default())
    }

    /// Whether the part is hidden on the frame the last `frame()` built, or
    /// `undefined` when the pack has no such part. An override shows from the next
    /// `frame()`.
    ///
    /// The companion to `partTransform`, which reports where a part *would* be
    /// whether or not it is drawn — a host following a part needs both.
    #[wasm_bindgen(js_name = isPartHidden)]
    pub fn is_part_hidden(&self, part: &str) -> Result<Option<bool>, JsValue> {
        with_player!(self, |p| p.is_part_hidden(part))
    }

    /// Whether the part is a **skinned** mesh — one whose vertices are drawn by
    /// bone skinning — or `undefined` when the pack has no such part.
    ///
    /// A skinned mesh cannot be followed with `partTransform`: its node stays at
    /// the setup position (near the character root) while the bones move the
    /// visible vertices, so a follower would snap to the root. A picker can use
    /// this to warn, or to steer the choice to a null / bone part. A rigid
    /// (deform-only) mesh follows correctly and reports `false`.
    #[wasm_bindgen(js_name = isPartSkinnedMesh)]
    pub fn is_part_skinned_mesh(&self, part: &str) -> Result<Option<bool>, JsValue> {
        with_player!(self, |p| p.is_part_skinned_mesh(part))
    }

    /// Index form of `isPartHidden`, for the `partIndex` an event carries or a
    /// slot in `partNames`; `undefined` when `part` is out of range.
    #[wasm_bindgen(js_name = isPartHiddenByIndex)]
    pub fn is_part_hidden_by_index(&self, part: u32) -> Result<Option<bool>, JsValue> {
        with_player!(self, |p| p.is_part_hidden_by_index(part))
    }

    /// Index form of `isPartSkinnedMesh`; `undefined` when `part` is out of range.
    #[wasm_bindgen(js_name = isPartSkinnedMeshByIndex)]
    pub fn is_part_skinned_mesh_by_index(&self, part: u32) -> Result<Option<bool>, JsValue> {
        with_player!(self, |p| p.is_part_skinned_mesh_by_index(part))
    }

    /// Every part name, in part-index order — what turns the `partIndex` an event
    /// carries back into something a human reads, and what fills a part picker.
    ///
    /// An unnamed part holds its slot as an empty string, so the array stays
    /// index-aligned. `length` is the part count, and unlike `partCount`, which
    /// is 0 until an animation is set up, it is there as soon as a pack is bound.
    #[wasm_bindgen(js_name = partNames)]
    pub fn part_names(&self) -> Result<Vec<String>, JsValue> {
        with_player!(self, |p| p.part_names().unwrap_or_default())
    }

    /// Every cellmap name in the pack, without the `.ssce` extension — the
    /// namespace `setPartCellOverride` takes.
    #[wasm_bindgen(js_name = cellmapNames)]
    pub fn cellmap_names(&self) -> Result<Vec<String>, JsValue> {
        with_player!(self, |p| p.cellmap_names().unwrap_or_default())
    }

    /// The cell names inside one cellmap — the other half of what
    /// `setPartCellOverride` takes.
    #[wasm_bindgen(js_name = cellNames)]
    pub fn cell_names(&self, #[wasm_bindgen(js_name = "cellmapName")] cellmap_name: &str) -> Result<Vec<String>, JsValue> {
        with_player!(self, |p| p.cell_names(cellmap_name).unwrap_or_default())
    }

    /// Drop every override on the root animation at once.
    #[wasm_bindgen(js_name = clearAllPartOverrides)]
    pub fn clear_all_part_overrides(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_all_part_overrides())
    }

    /// How many parts the root animation has; 0 before one is set up.
    #[wasm_bindgen(js_name = partCount)]
    pub fn part_count(&self) -> Result<usize, JsValue> {
        with_player!(self, |p| p.part_count())
    }

    // --- Motion blending: tracks and sources ---
    //
    // The track stack: tracks fold onto the setup pose in ascending order,
    // track 0 being what `setAnimation` establishes. A track's alpha is its
    // strength; a source's weight only sets proportions among the animations
    // sharing one track. A read of a track or source that does not exist answers
    // `undefined`; a command on one throws.

    /// Put `name` on `track`, replacing what it was playing. Track 0 is better set
    /// with `setAnimation`, which rebuilds the instance tree. On track 0 it still
    /// makes `name` the current animation.
    #[wasm_bindgen(js_name = setTrackAnimation)]
    pub fn set_track_animation(&self, track: u32, name: &str) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_animation(track, name).map_err(js_err)?)
    }

    /// Number of tracks, empty ones included; 0 before an animation is set up.
    #[wasm_bindgen(js_name = trackCount)]
    pub fn track_count(&self) -> Result<u32, JsValue> {
        with_player!(self, |p| p.track_count())
    }

    /// Silence a track. Track 0 is refused — fade it to alpha 0 instead.
    #[wasm_bindgen(js_name = clearTrack)]
    pub fn clear_track(&self, track: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.clear_track(track).map_err(js_err)?)
    }

    /// How much of `track` survives onto the pose below. Not clamped: above 1
    /// extrapolates, 0 or below contributes nothing.
    #[wasm_bindgen(js_name = setTrackAlpha)]
    pub fn set_track_alpha(&self, track: u32, alpha: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_alpha(track, alpha).map_err(js_err)?)
    }

    /// `track`'s alpha, or `undefined` when there is no such track.
    #[wasm_bindgen(js_name = trackAlpha)]
    pub fn track_alpha(&self, track: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.track_alpha(track))
    }

    /// `blend`: 0 = mix (lerp onto what is below), 1 = additive (offset from the setup pose).
    #[wasm_bindgen(js_name = setTrackBlend)]
    pub fn set_track_blend(&self, track: u32, blend: u32) -> Result<(), JsValue> {
        let blend = match blend {
            0 => crate::TrackBlend::Mix,
            1 => crate::TrackBlend::Additive,
            _ => return Err(js_error("blend must be 0 (mix) or 1 (additive)")),
        };
        with_player!(self, |p| p.set_track_blend(track, blend).map_err(js_err)?)
    }

    /// 0 = mix, 1 = additive.
    #[wasm_bindgen(js_name = trackBlend)]
    pub fn track_blend(&self, track: u32) -> Result<Option<u32>, JsValue> {
        with_player!(self, |p| p.track_blend(track).map(|b| match b {
            crate::TrackBlend::Mix => 0,
            crate::TrackBlend::Additive => 1,
        }))
    }

    /// `sync`: 0 = free (an animation laid on the track starts from its head),
    /// 1 = start (it starts at the phase track 0 stands at). Set it before
    /// laying; `setAnimation` resets every track to free.
    #[wasm_bindgen(js_name = setTrackSync)]
    pub fn set_track_sync(&self, track: u32, sync: u32) -> Result<(), JsValue> {
        let sync = match sync {
            0 => crate::TrackSync::Free,
            1 => crate::TrackSync::Start,
            _ => return Err(js_error("sync must be 0 (free) or 1 (start)")),
        };
        with_player!(self, |p| p.set_track_sync(track, sync).map_err(js_err)?)
    }

    /// 0 = free, 1 = start.
    #[wasm_bindgen(js_name = trackSync)]
    pub fn track_sync(&self, track: u32) -> Result<Option<u32>, JsValue> {
        with_player!(self, |p| p.track_sync(track).map(|s| match s {
            crate::TrackSync::Free => 0,
            crate::TrackSync::Start => 1,
        }))
    }

    /// Fade `track` to `name` over `durationMs`, starting from whatever it is
    /// playing. Advanced by `frame()`. On track 0, `name` takes over from the
    /// call on: it is the current animation, its state is what `isFinished`
    /// reports, and it plays with the speed, direction and loop count the page
    /// set. The instance tree is not rebuilt; the instance and effect parts
    /// belong to the pack, so the running children carry on.
    pub fn crossfade(&self, track: u32, name: &str, #[wasm_bindgen(js_name = "durationMs")] duration_ms: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.crossfade(track, name, duration_ms).map_err(js_err)?)
    }

    /// Drive `track`'s alpha to `target` over `durationMs`. Fading track 0 to 0
    /// settles the character onto the setup pose.
    #[wasm_bindgen(js_name = fadeTrack)]
    pub fn fade_track(&self, track: u32, target: f32, #[wasm_bindgen(js_name = "durationMs")] duration_ms: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.fade_track(track, target, duration_ms).map_err(js_err)?)
    }

    /// How far the fade on `track` has got, 0 to 1; `undefined` when it is not fading.
    #[wasm_bindgen(js_name = trackFadeProgress)]
    pub fn track_fade_progress(&self, track: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.track_fade_progress(track))
    }

    /// Stop the fade on `track`, leaving alpha and weights where they stand.
    #[wasm_bindgen(js_name = cancelTrackFade)]
    pub fn cancel_track_fade(&self, track: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.cancel_track_fade(track).map_err(js_err)?)
    }

    /// Seek `track`'s animation — how a continuous-control axis is driven.
    #[wasm_bindgen(js_name = setTrackFrame)]
    pub fn set_track_frame(&self, track: u32, frame: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_frame(track, frame).map_err(js_err)?)
    }

    /// `track`'s playhead, or `undefined` when there is no such track.
    #[wasm_bindgen(js_name = trackFrame)]
    pub fn track_frame(&self, track: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.track_frame(track))
    }

    /// `track`'s own playback speed; 0 parks it, which is how a scrubbed axis
    /// stays where `setTrackFrame` puts it.
    #[wasm_bindgen(js_name = setTrackSpeed)]
    pub fn set_track_speed(&self, track: u32, speed: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_speed(track, speed).map_err(js_err)?)
    }

    // A track's playback settings are the track's, not its animation's: they
    // reach every animation on it now, both sides of a crossfade included, and
    // every one laid on it later. Track 0's are the transport calls above
    // (`setSpeedScale` and the rest). The loop count is the exception: it
    // belongs to the animation, and laying another one starts it looping
    // forever again.

    /// `track`'s speed (see `setTrackSpeed`), or `undefined` when there is no such track.
    #[wasm_bindgen(js_name = trackSpeed)]
    pub fn track_speed(&self, track: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.track_speed(track))
    }

    /// `setFrameRate` for one track.
    #[wasm_bindgen(js_name = setTrackFrameRate)]
    pub fn set_track_frame_rate(&self, track: u32, fps: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_frame_rate(track, fps).map_err(js_err)?)
    }

    /// The rate `track`'s animation plays at, the override or the authored
    /// rate; 0 for a track with neither.
    #[wasm_bindgen(js_name = trackFrameRate)]
    pub fn track_frame_rate(&self, track: u32) -> Result<Option<i32>, JsValue> {
        with_player!(self, |p| p.track_frame_rate(track))
    }

    /// `setFrameSkipEnabled` for one track.
    #[wasm_bindgen(js_name = setTrackFrameSkipEnabled)]
    pub fn set_track_frame_skip_enabled(&self, track: u32, skip: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_frame_skip_enabled(track, skip).map_err(js_err)?)
    }

    /// Whether `track` skips frames to keep time, or `undefined` when there is no such track.
    #[wasm_bindgen(js_name = trackFrameSkipEnabled)]
    pub fn track_frame_skip_enabled(&self, track: u32) -> Result<Option<bool>, JsValue> {
        with_player!(self, |p| p.track_frame_skip_enabled(track))
    }

    /// `setPlaybackDirection` for one track, with the same `0` / `1` values.
    #[wasm_bindgen(js_name = setTrackPlaybackDirection)]
    pub fn set_track_playback_direction(&self, track: u32, direction: i32, style: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_playback_direction(track, PlaybackDirection::from_wire(direction), PlaybackStyle::from_wire(style)).map_err(js_err)?)
    }

    /// 0 = forward, 1 = backward.
    #[wasm_bindgen(js_name = trackPlaybackDirection)]
    pub fn track_playback_direction(&self, track: u32) -> Result<Option<i32>, JsValue> {
        with_player!(self, |p| p.track_playback_direction(track).map(PlaybackDirection::as_wire))
    }

    /// 0 = normal, 1 = ping-pong.
    #[wasm_bindgen(js_name = trackPlaybackStyle)]
    pub fn track_playback_style(&self, track: u32) -> Result<Option<i32>, JsValue> {
        with_player!(self, |p| p.track_playback_style(track).map(PlaybackStyle::as_wire))
    }

    /// How many times `track`'s animation plays before it holds its last
    /// frame; `-1` (or `0`) loops forever. Set it after laying the animation:
    /// one is laid looping forever. On track 0 this is `setLoopCount`, and the
    /// player keeps the count for every animation laid there.
    #[wasm_bindgen(js_name = setTrackLoopCount)]
    pub fn set_track_loop_count(&self, track: u32, count: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_loop_count(track, count).map_err(js_err)?)
    }

    /// `-1` for a track that loops forever; `undefined` for one with no animation.
    #[wasm_bindgen(js_name = trackLoopCount)]
    pub fn track_loop_count(&self, track: u32) -> Result<Option<i32>, JsValue> {
        with_player!(self, |p| p.track_loop_count(track))
    }

    /// Whether `track`'s animation has played its loop count out and holds its
    /// last frame. A state, as `isFinished` is for track 0; there is no edge.
    #[wasm_bindgen(js_name = isTrackFinished)]
    pub fn is_track_finished(&self, track: u32) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_track_finished(track))
    }

    /// Whether the last `frame()` wrapped `track`'s animation back to its
    /// start, as `justLooped` is for track 0.
    #[wasm_bindgen(js_name = trackJustLooped)]
    pub fn track_just_looped(&self, track: u32) -> Result<bool, JsValue> {
        with_player!(self, |p| p.track_just_looped(track))
    }

    /// How far into a crossfade on `track` the outgoing animation keeps firing
    /// events: while its share of the track, `1 - progress`, is at least
    /// `threshold`. The default, `Infinity`, silences it from the moment the
    /// fade begins; `0.5` keeps it firing for the first half. Kept by the track.
    /// The update that completes the fade has already released the outgoing
    /// animation, so it fires nothing there, even at `0`.
    #[wasm_bindgen(js_name = setTrackOutgoingEventThreshold)]
    pub fn set_track_outgoing_event_threshold(&self, track: u32, threshold: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_track_outgoing_event_threshold(track, threshold).map_err(js_err)?)
    }

    /// The threshold the outgoing side of a crossfade on `track` fires its events
    /// at, or `undefined` when there is no such track.
    #[wasm_bindgen(js_name = trackOutgoingEventThreshold)]
    pub fn track_outgoing_event_threshold(&self, track: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.track_outgoing_event_threshold(track))
    }

    /// The source carrying `track`'s animation; `undefined` when it has none.
    #[wasm_bindgen(js_name = trackMainSource)]
    pub fn track_main_source(&self, track: u32) -> Result<Option<u32>, JsValue> {
        with_player!(self, |p| p.track_main_source(track))
    }

    /// Lay `name` on `track` beside what it already carries, at `weight`, and
    /// return its handle. On an empty track it becomes the main source.
    #[wasm_bindgen(js_name = addTrackSource)]
    pub fn add_track_source(&self, track: u32, name: &str, weight: f32) -> Result<u32, JsValue> {
        with_player!(self, |p| p.add_track_source(track, name, weight).map_err(js_err)?)
    }

    /// A source's share **within its track**; weights are ratios.
    #[wasm_bindgen(js_name = setSourceWeight)]
    pub fn set_source_weight(&self, source: u32, weight: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_source_weight(source, weight).map_err(js_err)?)
    }

    /// `source`'s weight within its track, or `undefined` when there is no such source.
    #[wasm_bindgen(js_name = sourceWeight)]
    pub fn source_weight(&self, source: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.source_weight(source))
    }

    /// Seek one source — how a page keeps sources of different lengths in step.
    #[wasm_bindgen(js_name = setSourceFrame)]
    pub fn set_source_frame(&self, source: u32, frame: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_source_frame(source, frame).map_err(js_err)?)
    }

    /// `source`'s playhead, or `undefined` when there is no such source.
    #[wasm_bindgen(js_name = sourceFrame)]
    pub fn source_frame(&self, source: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.source_frame(source))
    }

    /// The weight at or above which `source` fires its events. Only track 0's
    /// main source fires by default (the default threshold is `Infinity`); lower
    /// this to the source's weight or below to have it fire too.
    #[wasm_bindgen(js_name = setSourceEventThreshold)]
    pub fn set_source_event_threshold(&self, source: u32, threshold: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_source_event_threshold(source, threshold).map_err(js_err)?)
    }

    /// The weight `source` must reach for its events to fire, or `undefined` when
    /// there is no such source.
    #[wasm_bindgen(js_name = sourceEventThreshold)]
    pub fn source_event_threshold(&self, source: u32) -> Result<Option<f32>, JsValue> {
        with_player!(self, |p| p.source_event_threshold(source))
    }

    // --- Events ---
    //
    // Polled after `frame()`, which is what advanced the clock. All four
    // describe that tick and are replaced by the next one.

    /// Whether the last `frame()` was the first to run after a `play()` /
    /// `playFrom()` — true for exactly one call. Not raised by `resume()`, which
    /// carries on rather than starting.
    #[wasm_bindgen(js_name = justStarted)]
    pub fn just_started(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.just_started())
    }

    /// Whether the last `frame()` crossed a loop boundary. One report per call
    /// however many cycles it crossed.
    #[wasm_bindgen(js_name = justLooped)]
    pub fn just_looped(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.just_looped())
    }

    /// Whether the last `frame()` **completed** playback — true for exactly one
    /// call, unlike the sticky `isFinished`. Never true under an infinite loop,
    /// and not raised by `stop()`.
    #[wasm_bindgen(js_name = justFinished)]
    pub fn just_finished(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.just_finished())
    }

    /// Timeline events the last `frame()` crossed, as an array of plain objects
    /// tagged by `kind`:
    ///
    /// ```js
    /// { kind: 'userData', partIndex, integer?, rect?, point?, text? }
    /// { kind: 'signal', partIndex, commandId, params: [{ id, value }] }
    /// { kind: 'audio', partIndex, soundName, soundListNameHash, soundNameHash, loopNum }
    /// ```
    ///
    /// Every kind also carries `frameNo` (the frame the key is authored on),
    /// `partName`, and `source`: the handle of the source on the track stack
    /// that fired it, which tells events apart once another source has opted in
    /// with `setSourceEventThreshold`.
    ///
    /// **Frames skipped over are still represented**: a long tick reports every
    /// frame it stepped through, not just the one it landed on. Empty on a tick
    /// that crossed nothing, and on a culled player, which does not advance; a
    /// hidden one reports as usual.
    pub fn events(&self) -> Result<js_sys::Array, JsValue> {
        with_player!(self, |p| {
            let out = js_sys::Array::new();
            for event in p.events() {
                out.push(&event_to_js(event));
            }
            out
        })
    }

    /// The part's transform on the current frame as the 2D affine
    /// `[m00, m01, m10, m11, tx, ty]` — the same six numbers `ssplayer-webgl`'s
    /// `getPartTransform` returns, in animation-local (Y-down) space, with
    /// neither `setTransform` nor the canvas projection applied.
    ///
    /// Empty when no animation is set up or `part` is out of range. Read it
    /// after `frame()`: it describes the frame that produced. Hidden parts still
    /// report where they would have been.
    #[wasm_bindgen(js_name = partTransformByIndex)]
    pub fn part_transform_by_index(&self, part: u32) -> Result<Vec<f32>, JsValue> {
        with_player!(self, |p| p.part_transform_by_index(part).map(|m| m.to_vec()).unwrap_or_default())
    }

    /// Place this player in the scene, in pixels from the canvas centre, with
    /// `y` measured **downward** (as `partTransform` reports, and as ForWeb's
    /// `offsetY` means it). `rotation` is in radians.
    #[wasm_bindgen(js_name = setTransform)]
    pub fn set_transform(&self, x: f32, y: f32, #[wasm_bindgen(js_name = "scaleX")] scale_x: f32, #[wasm_bindgen(js_name = "scaleY")] scale_y: f32, rotation: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_transform(x, y, scale_x, scale_y, rotation))
    }

    /// Back to the identity placement (centred, unscaled, unrotated).
    #[wasm_bindgen(js_name = resetTransform)]
    pub fn reset_transform(&self) -> Result<(), JsValue> {
        with_player!(self, |p| p.reset_transform())
    }

    /// The authored canvas of the animation now playing, as
    /// `{ x, y, width, height }` in player-local units — the box
    /// [`SsPlayerWeb::fit_into`] fits when you pass no `frame` of your own.
    ///
    /// `undefined` when no animation is set up. It is the frame the artist
    /// composed in, placed against the origin by the animation's pivot, not a
    /// measured bounding box.
    #[wasm_bindgen(js_name = canvasRect)]
    pub fn canvas_rect(&self) -> Result<JsValue, JsValue> {
        with_player!(self, |p| match p.canvas_rect() {
            Some(rect) => {
                let out = js_sys::Object::new();
                set_number(&out, "x", rect.x);
                set_number(&out, "y", rect.y);
                set_number(&out, "width", rect.width);
                set_number(&out, "height", rect.height);
                out.into()
            }
            None => JsValue::UNDEFINED,
        })
    }

    /// Fit the animation into a `width` x `height` box and place it there, as
    /// `setTransform` would. Returns what was written, as
    /// `{ x, y, scaleX, scaleY }`.
    ///
    /// ```js
    /// player.fitInto(canvas.width, canvas.height, { fit: 'contain', align: 'bottom' });
    /// ```
    ///
    /// Every field of the options object is optional:
    ///
    /// * `fit` — `'contain'` (default) | `'cover'` | `'none'`
    /// * `align` — `'center'` (default), `'top'`, `'bottom'`, `'left'`,
    ///   `'right'`, `'top-left'`, `'top-right'`, `'bottom-left'`,
    ///   `'bottom-right'`
    /// * `frame` — `{ x, y, width, height }` in player-local units. Supply it and
    ///   nothing is read from the pack
    /// * `offsetX` / `offsetY` — pixels, applied **after** the fit
    /// * `scale` — a multiplier **on top of** the fit's scale (default 1)
    /// * `flipX` / `flipY` — mirrors; the alignment follows them
    /// * `rotation` — radians, passed straight through
    ///
    /// The size is in **canvas pixels**, so call it again on resize and after
    /// `setAnimation` when the canvas differs. A collapsed box, or no animation,
    /// places the player centred and unscaled rather than throwing. An
    /// unrecognised `fit` or `align` does throw, naming what it accepts.
    #[wasm_bindgen(js_name = fitInto)]
    pub fn fit_into(&self, width: f32, height: f32, options: Option<js_sys::Object>) -> Result<js_sys::Object, JsValue> {
        let placement = read_placement(options.as_ref())?;
        with_player!(self, |p| {
            let placed = p.fit_into(width, height, &placement);
            let out = js_sys::Object::new();
            set_number(&out, "x", placed.x);
            set_number(&out, "y", placed.y);
            set_number(&out, "scaleX", placed.scale_x);
            set_number(&out, "scaleY", placed.scale_y);
            out
        })
    }

    /// Draw order within the canvas; lower draws first.
    #[wasm_bindgen(js_name = setOrder)]
    pub fn set_order(&self, order: i32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_order(order))
    }

    /// The draw order `setOrder` set.
    pub fn order(&self) -> Result<i32, JsValue> {
        with_player!(self, |p| p.order())
    }

    /// Hide this player. A hidden player draws nothing but keeps playing: its
    /// playhead advances and its events are reported.
    #[wasm_bindgen(js_name = setVisible)]
    pub fn set_visible(&self, visible: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_visible(visible))
    }

    /// Whether this player draws, as `setVisible` set it.
    #[wasm_bindgen(js_name = isVisible)]
    pub fn is_visible(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_visible())
    }

    /// Cull this player. A culled player is skipped by both update and draw, so
    /// it costs nothing and its playhead stops where it was.
    #[wasm_bindgen(js_name = setCulled)]
    pub fn set_culled(&self, culled: bool) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_culled(culled))
    }

    /// Whether this player is culled, as `setCulled` set it.
    #[wasm_bindgen(js_name = isCulled)]
    pub fn is_culled(&self) -> Result<bool, JsValue> {
        with_player!(self, |p| p.is_culled())
    }

    /// Player-level fade in 0..1, multiplied into every part — so overlapping
    /// parts read more opaque than `alpha`, unless the canvas fades each player
    /// as one layer (`SsSurfaceWeb.setGroupAlpha`).
    #[wasm_bindgen(js_name = setAlpha)]
    pub fn set_alpha(&self, alpha: f32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_alpha(alpha))
    }

    /// The player-level fade in effect, after `setAlpha` clamped it to 0..1.
    pub fn alpha(&self) -> Result<f32, JsValue> {
        with_player!(self, |p| p.alpha())
    }

    /// Player-level tint as `0xRRGGBB`, multiplied into every part after the
    /// PartColor blend. `0xffffff` (the default) leaves colours untouched — the
    /// same property `tint` names on `@spritestudio/ssplayer-webgl`.
    #[wasm_bindgen(js_name = setTint)]
    pub fn set_tint(&self, rgb: u32) -> Result<(), JsValue> {
        with_player!(self, |p| p.set_tint(rgb))
    }

    /// The player-level tint as `0xRRGGBB`.
    pub fn tint(&self) -> Result<u32, JsValue> {
        with_player!(self, |p| p.tint())
    }

    /// Draw this one playhead once at each member's placement: a crowd that costs
    /// one player's evaluation and draw calls, however large.
    ///
    /// `placements` holds six numbers a member — `x, y, scaleX, scaleY, rotation,
    /// alpha`, the first five in `setTransform` terms and composed under it, the
    /// alpha multiplied into the player's — and `tints`, when given, one
    /// `0xRRGGBB` a member. An empty array draws the player once again. Throws,
    /// leaving the crowd as it was, when `placements` is not a whole number of
    /// members, `tints` does not match it, or there are more than 4096.
    ///
    /// Everything else is shared: the frame, the events (reported once), the
    /// masks and the effects. Each draw is issued for every member in turn, so
    /// where two members overlap their parts interleave, and masks clip
    /// correctly only where members do not overlap.
    #[wasm_bindgen(js_name = setCrowd)]
    pub fn set_crowd(&self, placements: &[f32], tints: Option<Vec<u32>>) -> Result<(), JsValue> {
        const STRIDE: usize = 6;
        if !placements.len().is_multiple_of(STRIDE) {
            return Err(js_error(format!("setCrowd: {} numbers are not a whole number of members, six apiece", placements.len())));
        }
        let count = placements.len() / STRIDE;
        if count > MAX_CROWD_MEMBERS {
            return Err(js_error(format!("setCrowd: a crowd of {count} is past the {MAX_CROWD_MEMBERS} one player draws")));
        }
        if let Some(tints) = &tints
            && tints.len() != count
        {
            return Err(js_error(format!("setCrowd: {} tints for {count} members", tints.len())));
        }
        let member = |i: usize| {
            let [x, y, scale_x, scale_y, rotation, alpha] = placements[i * STRIDE..i * STRIDE + STRIDE].try_into().expect("a whole member");
            CrowdMember { x, y, scale_x, scale_y, rotation, alpha, tint: tints.as_ref().map_or(CrowdMember::default().tint, |tints| tints[i]) }
        };
        with_player!(self, |p| p.set_crowd_from((0..count).map(member)))
    }

    /// How many members `setCrowd` last gave this player; 0 when it draws once.
    #[wasm_bindgen(js_name = crowdCount)]
    pub fn crowd_count(&self) -> Result<usize, JsValue> {
        with_player!(self, |p| p.crowd().len())
    }

    /// The authored canvas size of the selected animation, as `[width, height]`,
    /// or an empty array when nothing is loaded. Useful for scaling a character
    /// to fit the element it was dropped into.
    #[wasm_bindgen(js_name = canvasSize)]
    pub fn canvas_size(&self) -> Result<Vec<f32>, JsValue> {
        with_player!(self, |p| p.canvas_size().map(|(w, h)| vec![w, h]).unwrap_or_default())
    }

    /// Remove this player from its canvas. Safe to call twice; afterwards every
    /// method on this handle reports that it is destroyed rather than acting on
    /// whichever player later reuses the slot.
    pub fn destroy(&self) {
        let ctx = &mut *self.ctx.borrow_mut();
        let WebContext { surfaces, renderer, encoded_textures, .. } = ctx;
        if let Some(entry) = surfaces.get_mut(self.surface) {
            // Its texture overrides live in the page's renderer, which outlives it.
            if let Some(player) = entry.players.get_mut(self.id) {
                for key in player.override_keys() {
                    renderer.forget_texture(key);
                    encoded_textures.remove(&key);
                }
            }
            entry.players.remove(self.id);
        }
    }
}

/// One event as a plain JS object, tagged by `kind`.
///
/// Hand-built rather than serde-derived: the `web` feature carries no
/// serialisation crate, and one small object per event is not worth adding one
/// for. Optional UserData fields are simply absent when unset, which is what
/// distinguishes "the animator left it blank" from "it is zero".
fn event_to_js(event: &SsEvent) -> JsValue {
    let out = js_sys::Object::new();
    let set = |key: &str, value: JsValue| {
        let _ = js_sys::Reflect::set(&out, &JsValue::from_str(key), &value);
    };
    // On every kind, because both answer "where did this come from": the frame
    // is the one the key is **authored** on, which is not the frame the tick
    // landed on when several were crossed at once.
    set("frameNo", event.frame_no().into());
    set("partName", JsValue::from_str(event.part_name()));
    // The source on the track stack that fired it, as `trackMainSource` and
    // `addTrackSource` name it.
    set("source", event.source().into());
    match event {
        SsEvent::UserData(u) => {
            set("kind", JsValue::from_str("userData"));
            set("partIndex", u.part_index.into());
            if let Some(v) = u.integer {
                set("integer", v.into());
            }
            if let Some(r) = u.rect {
                set("rect", js_sys::Float32Array::from(&r[..]).into());
            }
            if let Some(p) = u.point {
                set("point", js_sys::Float32Array::from(&p[..]).into());
            }
            if let Some(t) = &u.text {
                set("text", JsValue::from_str(t));
            }
        }
        SsEvent::Signal(s) => {
            set("kind", JsValue::from_str("signal"));
            set("partIndex", s.part_index.into());
            set("commandId", JsValue::from_str(&s.command_id));
            let params = js_sys::Array::new();
            for param in &s.params {
                let entry = js_sys::Object::new();
                let _ = js_sys::Reflect::set(&entry, &JsValue::from_str("id"), &JsValue::from_str(&param.id));
                let value = match &param.value {
                    SignalValue::Bool(b) => JsValue::from_bool(*b),
                    SignalValue::Index(i) | SignalValue::Integer(i) => (*i).into(),
                    SignalValue::Floating(f) => (*f).into(),
                    SignalValue::Text(t) => JsValue::from_str(t),
                    SignalValue::None => JsValue::NULL,
                };
                let _ = js_sys::Reflect::set(&entry, &JsValue::from_str("value"), &value);
                params.push(&entry);
            }
            set("params", params.into());
        }
        SsEvent::Audio(a) => {
            set("kind", JsValue::from_str("audio"));
            set("partIndex", a.part_index.into());
            set("soundName", JsValue::from_str(&a.sound_name));
            set("soundListNameHash", a.sound_list_name_hash.into());
            set("soundNameHash", a.sound_name_hash.into());
            set("loopNum", a.loop_num.into());
        }
    }
    out.into()
}
