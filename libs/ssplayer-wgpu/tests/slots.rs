//! Instance / effect **slot stepping**.
//!
//! Whose clock moves and what gets drawn are different questions, and the player
//! answers them in two separate walks for a reason: the runtime drops `Hide`-ed
//! parts from `draw_order` / `draw_batches` entirely. A player that steps its
//! slots from the draw walk therefore stops stepping a slot the moment its part
//! is hidden — and an independently-played child, which runs on its own elapsed
//! time rather than the parent's frame, then freezes and resumes late by exactly
//! the time it spent hidden. That is the mistake to avoid, and
//! `Instance.ssab` ships `INDEP_MID_INFINITE_HIDE` — an independent infinite
//! child hidden through the middle of the parent's timeline — for the check.
//!
//! The player's other loop-edge rule — read the pulse from `Context::just_looped`
//! rather than inferring it from "the frame went backwards" — is checked on the
//! pulse itself, which the slots are stepped with and `just_looped()` reports in
//! the same tick. Reverse and ping-pong playback are what tell the two apart:
//! the frame runs backwards on every tick, so the inference pulses on every
//! tick. What the slots then do is not visible today — a synced child or effect
//! is recomputed from the parent's frame on every tick and an independent one
//! ignores the parent's edge, so these fixtures draw the same frames whether
//! the slots re-arm every tick or never — which is why the check is on the
//! pulse.
//!
//! Skips cleanly when no GPU adapter is available: stepping happens inside
//! `SSScene::update`, which borrows a device.

use ssplayer_wgpu::{MaskBackend, PlaybackDirection, PlaybackStyle, Retention, SSPlayer, SSRenderer, SSScene, SceneConfig};

const W: u32 = 256;
const H: u32 = 256;

fn asset_dir() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/overall")
}

/// A fixture that does not load fails the test rather than skipping it, which
/// would report `ok` having checked nothing. `fixtures.rs` says the same once for
/// the whole suite.
const FIXTURE: &str = "the fixture did not load; run scripts/deploy-examples.sh";

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::default(), compatible_surface: None, force_fallback_adapter: false, apply_limit_buckets: false })).ok()?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some((device, queue))
}

/// `Instance.ssab` with its referenced pack registered, playing `anime_1` — the
/// animation whose instance parts carry the authored hide windows.
fn instance_player() -> SSPlayer {
    let parent = std::fs::read(format!("{}/Instance.ssab", asset_dir())).expect(FIXTURE);
    let source = std::fs::read(format!("{}/Instance_SourceAnime.ssab", asset_dir())).expect(FIXTURE);
    let mut player = SSPlayer::new();
    player.add_ssab("Instance_SourceAnime", &source).expect(FIXTURE);
    player.load_ssab("Instance", &parent).expect(FIXTURE);
    player.set_animation("anime_1").expect(FIXTURE);
    player.play();
    player
}

/// Part index of `name` in `Instance.ssab`, so the tests name the authored part
/// rather than hard-coding an index the fixture is free to renumber. A part the
/// fixture no longer carries fails the test: without it there is nothing to check.
fn part_index(name: &str) -> usize {
    let bytes = std::fs::read(format!("{}/Instance.ssab", asset_dir())).expect(FIXTURE);
    // SAFETY: the file is the converter's own output, loaded the same way the
    // player loads it.
    let ab = unsafe { ssab::ssab::ss::format::root_as_ss_anime_binary_unchecked(&bytes) };
    ab.parts().iter().position(|p| p.name() == name).unwrap_or_else(|| panic!("Instance.ssab no longer carries {name}; this test would prove nothing"))
}

fn child_frame(player: &SSPlayer, part_idx: usize) -> f32 {
    player.instance_child_frames().iter().find(|&&(i, _)| i == part_idx).map(|&(_, f)| f).expect("no instance child at that part index")
}

/// Step `player` one tick at a time, sampling one child's frame after each.
fn sample_child_frames(player: &mut SSPlayer, part_idx: usize, ticks: usize) -> Option<Vec<f32>> {
    let (device, queue) = gpu()?;
    let mut renderer = SSRenderer::new(&device);
    let mut scene = SSScene::new(&device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
    scene.set_viewport(&queue, W as f32, H as f32, false);

    let mut frames = Vec::with_capacity(ticks);
    for _ in 0..ticks {
        scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [player]);
        frames.push(child_frame(player, part_idx));
    }
    Some(frames)
}

/// The clock of an independently-played child is not the draw order's business:
/// it keeps advancing while the part is hidden, so the child is where it should
/// be when it comes back rather than resuming late.
#[test]
fn a_hidden_independent_child_keeps_its_clock() {
    let mut player = instance_player();
    let part_idx = part_index("INDEP_MID_INFINITE_HIDE");
    // The parent runs 0..60; the part is hidden for 51 of those frames.
    let Some(frames) = sample_child_frames(&mut player, part_idx, 61) else {
        eprintln!("no GPU adapter available, skipping");
        return;
    };

    // Start measuring once the child is actually running: before its playback
    // key fires it sits still for legitimate reasons.
    let Some(start) = frames.windows(2).position(|w| w[0] != w[1]) else {
        panic!("the independent child never advanced at all — the fixture or the slot wiring changed");
    };

    // At 60 fps with a 1/60 s tick the child moves a frame per tick, so the only
    // repeats should be the wrap at the loop edge.
    let mut run = 1usize;
    let mut worst = (1usize, 0usize); // (length, tick where it ended)
    for (i, w) in frames[start..].windows(2).enumerate() {
        run = if w[0] == w[1] { run + 1 } else { 1 };
        if run > worst.0 {
            worst = (run, start + i + 1);
        }
    }
    assert!(worst.0 <= 2, "the independent child's frame stood still for {} ticks (up to tick {}): its clock stopped while the part was hidden, which is what stepping from the draw order does. frames={frames:?}", worst.0, worst.1);
}

/// `Effect.ssab` playing `anime_1`, whose parts are all effects or nulls — so
/// every primitive it draws is a particle.
fn effect_player() -> SSPlayer {
    let bytes = std::fs::read(format!("{}/Effect.ssab", asset_dir())).expect(FIXTURE);
    let mut player = SSPlayer::new();
    player.load_ssab("Effect", &bytes).expect(FIXTURE);
    player.set_animation("anime_1").expect(FIXTURE);
    player.play();
    player
}

/// Upload every atlas in the asset dir, keyed as the reference-mode packs name them.
fn load_textures(renderer: &mut SSRenderer, device: &wgpu::Device, queue: &wgpu::Queue) {
    for entry in std::fs::read_dir(asset_dir()).unwrap().flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("png") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let img = image::open(&path).unwrap().to_rgba8();
        let (w, h) = img.dimensions();
        renderer.upload_texture(device, queue, ssruntime::fnv1a_hash_str(stem), &img, (w, h), Retention::Retain);
    }
}

/// Draw `scene` into a fresh W x H target and read it back as RGBA8.
fn render(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &SSRenderer, scene: &SSScene) -> Vec<u8> {
    let color = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = color.create_view(&wgpu::TextureViewDescriptor::default());
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (W * H * 4) as u64, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    {
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store }, depth_slice: None })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        scene.draw(renderer, &mut rpass);
    }
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo { texture: &color, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        wgpu::TexelCopyBufferInfo { buffer: &buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(W * 4), rows_per_image: Some(H) } },
        wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
    );
    queue.submit(std::iter::once(encoder.finish()));
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None }).unwrap();
    rx.recv().unwrap().unwrap();
    let data = buffer.slice(..).get_mapped_range().unwrap().to_vec();
    buffer.unmap();
    data
}

/// A hidden effect part steps without building particles, and its clock still
/// moves: shown again, it draws what a player that never hid it draws. The
/// fixture's effects start on frame 0 and on a later key, synced and
/// independent, and the particles are checked to be there, so two players
/// drawing none would not pass.
#[test]
fn a_hidden_effect_draws_what_the_never_hidden_draws_once_shown() {
    let (mut shown, mut hidden) = (effect_player(), effect_player());
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter available, skipping");
        return;
    };
    let mut renderer = SSRenderer::new(&device);
    load_textures(&mut renderer, &device, &queue);
    let make_scene = || {
        let mut scene = SSScene::new(&device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
        scene.set_viewport(&queue, W as f32, H as f32, false);
        scene
    };
    let (mut shown_scene, mut hidden_scene) = (make_scene(), make_scene());

    let mut compared = 0;
    for tick in 0..90 {
        // Part 0 is the root, so the cascade hides every effect part with it.
        if tick == 10 {
            hidden.set_part_visibility_override_by_index(0, true, true).unwrap();
        }
        if tick == 50 {
            hidden.clear_part_visibility_override_by_index(0).unwrap();
        }
        shown_scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut shown]);
        hidden_scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut hidden]);
        if (10..50).contains(&tick) {
            assert_eq!(hidden_scene.stats().prims, 0, "tick {tick}: the hidden player still draws");
        }
        if tick < 60 {
            continue;
        }
        let (prims, hidden_prims) = (shown_scene.stats().prims, hidden_scene.stats().prims);
        assert_eq!(prims, hidden_prims, "tick {tick}: {hidden_prims} particles where the never-hidden player draws {prims} — the effect lost the time it spent hidden");
        assert!(render(&device, &queue, &renderer, &shown_scene) == render(&device, &queue, &renderer, &hidden_scene), "tick {tick}: the effect draws differently from the never-hidden player's — it lost the time it spent hidden");
        if prims > 0 {
            compared += 1;
        }
    }
    assert!(compared > 0, "no particle was drawn after the hidden stretch — the test would pass either way");
}

/// A synced child follows its parent on the tick its key is reached, too.
///
/// The slot seeks it to the parent-relative frame; the host's play() on that
/// tick then resets the controller to the section start, which the next step
/// seeks again. Drawing what the controller says after the play() rather than
/// the slot's frame put the child half a frame behind its parent on that tick.
#[test]
fn a_synced_child_follows_the_parent_on_its_transition_tick() {
    let mut player = instance_player();
    let part_idx = part_index("NO_KEY");
    let Some(frames) = sample_child_frames(&mut player, part_idx, 1) else {
        eprintln!("no GPU adapter available, skipping");
        return;
    };

    // A 1/60 s tick lands the 30 fps parent between frames, which is what makes
    // the section start and the parent-relative frame different numbers.
    let parent = player.frame_no();
    assert!(parent.fract() != 0.0, "the first tick landed on a whole frame ({parent}) — the test would pass either way");
    assert!((frames[0] - parent).abs() < 1e-3, "on its transition tick the synced child is at {} while its parent is at {parent}", frames[0]);
}

/// What a synced child carries is looked up at its own playhead, so that has to
/// stand where the slot put the child from its first tick on: a stopped player
/// takes no other.
#[test]
fn a_synced_child_that_starts_partway_draws_its_own_effects() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter available, skipping");
        return;
    };
    let mut renderer = SSRenderer::new(&device);
    load_textures(&mut renderer, &device, &queue);
    let parent = std::fs::read(format!("{}/Instance.ssab", asset_dir())).expect(FIXTURE);
    // In the place of the pack the instances name, one whose effects start on
    // frame 0 and on a later key.
    let effects = std::fs::read(format!("{}/Effect.ssab", asset_dir())).expect(FIXTURE);
    for frame in [15.0, 30.0, 40.0] {
        let mut player = SSPlayer::new();
        player.add_ssab("Instance_SourceAnime", &effects).expect(FIXTURE);
        player.load_ssab("Instance", &parent).expect(FIXTURE);
        player.set_animation("anime_1").expect(FIXTURE);
        player.set_transform(W as f32 / 2.0, H as f32 / 2.0, 0.25, 0.25, 0.0);
        let mut scene = SSScene::new(&device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
        scene.set_viewport(&queue, W as f32, H as f32, false);
        player.seek(frame);
        // No time passes, so the second tick can only draw what the first did.
        let mut draw = |player: &mut SSPlayer| {
            scene.update(&mut renderer, &device, &queue, 0.0, &mut [player]);
            (scene.stats().prims, render(&device, &queue, &renderer, &scene))
        };
        let first = draw(&mut player);
        // Anything that asks for the frame again; a player at rest keeps it.
        player.set_sub_frame_enabled(false);
        let second = draw(&mut player);
        assert!(second.0 > 0, "frame {frame}: no particle, so this proves nothing");
        assert_eq!(first.0, second.0, "frame {frame}: the particles of the first tick, and of the next");
        assert!(first.1 == second.1, "frame {frame}: the two ticks draw differently");
    }
}

/// The ticks on which `Instance.ssab` raised its loop pulse over `ticks` ticks
/// of 1/60 s, with the playhead running `direction` and `style` and looping
/// forever.
fn loop_pulses(direction: PlaybackDirection, style: PlaybackStyle, ticks: usize) -> Option<Vec<usize>> {
    let (device, queue) = gpu()?;
    let mut renderer = SSRenderer::new(&device);
    let mut scene = SSScene::new(&device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
    scene.set_viewport(&queue, W as f32, H as f32, false);

    let mut player = instance_player();
    player.set_playback_direction(direction, style);
    player.set_loop_count(-1);
    // Again, so the playhead starts from the head of the section for this direction.
    player.play();

    let mut pulses = Vec::new();
    for tick in 0..ticks {
        scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
        if player.just_looped() {
            pulses.push(tick);
        }
    }
    Some(pulses)
}

/// The loop edge the slots re-arm on comes once a cycle whichever way the
/// playhead runs.
///
/// Inferring it from "the frame went backwards" agrees only on forward, normal
/// playback: in reverse the frame goes backwards on every tick and forwards only
/// at the wrap, and in ping-pong it goes backwards for the whole return leg, so
/// the inference pulses on nearly every tick of those.
#[test]
fn the_loop_pulse_comes_once_a_cycle_whichever_way_the_playhead_runs() {
    // Forward and normal is the case both rules agree on, so it is the
    // yardstick: how many ticks one pass of the animation takes.
    let Some(forward) = loop_pulses(PlaybackDirection::Forward, PlaybackStyle::Normal, 480) else {
        eprintln!("no GPU adapter available, skipping");
        return;
    };
    let [first, second, ..] = forward[..] else {
        panic!("forward playback looped {} times in 480 ticks — the fixture changed. pulses={forward:?}", forward.len());
    };
    let pass = second - first;

    // A ping-pong cycle is the round trip. It comes in a little under two
    // passes, since the frames it turns on are not played twice.
    for (direction, style, cycle) in [(PlaybackDirection::Backward, PlaybackStyle::Normal, pass), (PlaybackDirection::Forward, PlaybackStyle::PingPong, 2 * pass), (PlaybackDirection::Backward, PlaybackStyle::PingPong, 2 * pass)] {
        let pulses = loop_pulses(direction, style, 3 * cycle).expect("the adapter went away");
        assert!(pulses.len() >= 2, "{direction:?}/{style:?}: {} loop pulses in three cycles — the pulse did not come round. pulses={pulses:?}", pulses.len());
        for gap in pulses.windows(2).map(|w| w[1] - w[0]) {
            assert!(gap.abs_diff(cycle) <= cycle / 10, "{direction:?}/{style:?}: loop pulses {gap} ticks apart where a cycle is about {cycle} — the pulse is off the cycle's edge, as reading it from the frame going backwards puts it. pulses={pulses:?}");
        }
    }
}

/// One renderer and scene, ticked at 60 Hz. `None` without an adapter.
struct Stage {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: SSRenderer,
    scene: SSScene,
}

impl Stage {
    fn new() -> Option<Self> {
        let Some((device, queue)) = gpu() else {
            eprintln!("no GPU adapter available, skipping");
            return None;
        };
        let mut renderer = SSRenderer::new(&device);
        load_textures(&mut renderer, &device, &queue);
        let mut scene = SSScene::new(&device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
        scene.set_viewport(&queue, W as f32, H as f32, false);
        Some(Self { device, queue, renderer, scene })
    }

    fn tick(&mut self, players: &mut [&mut SSPlayer]) {
        self.scene.update(&mut self.renderer, &self.device, &self.queue, 1.0 / 60.0, players);
    }

    /// The frames `part_idx`'s child of the first player stands on over `ticks` ticks.
    fn child_frames(&mut self, players: &mut [&mut SSPlayer], part_idx: usize, ticks: usize) -> Vec<f32> {
        (0..ticks)
            .map(|_| {
                self.tick(players);
                child_frame(players[0], part_idx)
            })
            .collect()
    }

    fn pixels(&self) -> Vec<u8> {
        render(&self.device, &self.queue, &self.renderer, &self.scene)
    }
}

/// A player that moves on every tick and draws nothing. A scene whose players
/// are all settled skips its update, which would hold a child still whatever the
/// player does with it; beside this one every update runs.
fn mover() -> SSPlayer {
    let mut player = instance_player();
    player.set_loop_count(0);
    player.set_visible(false);
    player
}

fn moves(frames: &[f32]) -> bool {
    frames.windows(2).all(|w| w[0] != w[1])
}

fn stands(frames: &[f32], at: f32) -> bool {
    frames.iter().all(|&frame| frame == at)
}

/// An independent child is held with its parent and carries on from the same
/// place, whether or not something else in the scene keeps the updates running.
#[test]
fn an_independent_child_holds_while_its_parent_is_paused() {
    let Some(mut stage) = Stage::new() else { return };
    let (mut player, mut mover) = (instance_player(), mover());
    let part_idx = part_index("INDEP_LOOP_INFINIT");
    let mut cast = [&mut player, &mut mover];
    assert!(moves(&stage.child_frames(&mut cast, part_idx, 5)), "fixture sanity: the child moves while its parent plays");

    cast[0].pause();
    let held = child_frame(cast[0], part_idx);
    let frames = stage.child_frames(&mut cast, part_idx, 10);
    assert!(stands(&frames, held), "the child ran on from {held} under a paused parent: {frames:?}");

    cast[0].resume();
    let frames = stage.child_frames(&mut cast, part_idx, 3);
    assert!(moves(&frames), "the child did not carry on with its parent: {frames:?}");
    assert!((frames[0] - held - 0.5).abs() < 1e-3, "the child resumed at {} rather than one tick on from {held}", frames[0]);
}

/// Stopping holds the child where it stands, and only `play` starts it again —
/// from its head, with the parent.
#[test]
fn an_independent_child_holds_once_its_parent_is_stopped() {
    let Some(mut stage) = Stage::new() else { return };
    let (mut player, mut mover) = (instance_player(), mover());
    let part_idx = part_index("INDEP_LOOP_INFINIT");
    let mut cast = [&mut player, &mut mover];
    let first_run = stage.child_frames(&mut cast, part_idx, 5);

    cast[0].stop();
    let held = child_frame(cast[0], part_idx);
    let frames = stage.child_frames(&mut cast, part_idx, 10);
    assert!(stands(&frames, held), "the child ran on from {held} under a stopped parent: {frames:?}");

    cast[0].play();
    assert_eq!(stage.child_frames(&mut cast, part_idx, 5), first_run, "the child did not start over with its parent");
}

/// The tick the parent ends on still moves the child; the ones after it do not.
#[test]
fn an_independent_child_moves_on_its_parents_last_tick_and_holds_after_it() {
    let Some(mut stage) = Stage::new() else { return };
    let (mut player, mut mover) = (instance_player(), mover());
    player.set_loop_count(1);
    let part_idx = part_index("INDEP_LOOP_INFINIT");
    let mut cast = [&mut player, &mut mover];

    let mut before = child_frame(cast[0], part_idx);
    for tick in 0.. {
        assert!(tick < 300, "the parent never finished");
        stage.tick(&mut cast);
        if cast[0].just_finished() {
            break;
        }
        before = child_frame(cast[0], part_idx);
    }
    let last = child_frame(cast[0], part_idx);
    assert_ne!(last, before, "the tick the parent finished on did not reach the child");

    let frames = stage.child_frames(&mut cast, part_idx, 10);
    assert!(stands(&frames, last), "the child ran on from {last} after its parent finished: {frames:?}");
}

/// Track 0 is what the children belong to: an overlay still playing once it has
/// finished keeps the pose moving and the updates running, and not the children.
#[test]
fn an_overlay_does_not_keep_an_independent_child_moving_past_track_zeros_end() {
    let Some(mut stage) = Stage::new() else { return };
    let mut player = instance_player();
    player.set_loop_count(1);
    player.set_track_animation(1, "anime_1").unwrap();
    player.set_track_loop_count(1, 0).unwrap();
    let part_idx = part_index("INDEP_LOOP_INFINIT");
    let mut cast = [&mut player];
    for tick in 0.. {
        assert!(tick < 300, "track 0 never finished");
        stage.tick(&mut cast);
        if cast[0].just_finished() {
            break;
        }
    }

    let last = child_frame(cast[0], part_idx);
    let mut frames = Vec::new();
    for _ in 0..10 {
        stage.tick(&mut cast);
        assert!(stage.scene.stats().uploaded_bytes > 0, "fixture sanity: the overlay keeps the updates running");
        frames.push(child_frame(cast[0], part_idx));
    }
    assert!(stands(&frames, last), "the child ran on from {last} after track 0 finished: {frames:?}");
}

/// Effect slots are held with their parent as instance slots are.
#[test]
fn an_independent_effect_holds_while_its_parent_is_paused() {
    let Some(mut stage) = Stage::new() else { return };
    let (mut player, mut mover) = (effect_player(), mover());
    let mut cast = [&mut player, &mut mover];
    for _ in 0..40 {
        stage.tick(&mut cast);
    }
    assert!(stage.scene.stats().prims > 0, "fixture sanity: particles are drawn");

    let held = stage.pixels();
    cast[0].pause();
    for _ in 0..10 {
        stage.tick(&mut cast);
    }
    assert!(stage.pixels() == held, "the particles ran on under a paused parent");

    cast[0].resume();
    for _ in 0..10 {
        stage.tick(&mut cast);
    }
    assert!(stage.pixels() != held, "the particles did not carry on with their parent");
}
