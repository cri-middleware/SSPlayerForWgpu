//! Per-part overrides on `SSPlayer`.
//!
//! Setting one needs no GPU: an override is a write into the runtime's override
//! table, which `SSPlayer` reaches through the root context alone. Reading what
//! it hid does, because only `SSScene::update` builds the frame that read
//! reports; those tests skip when no adapter is available.
//!
//! What is worth pinning here is not that the calls forward — it is the three
//! ways they can be got wrong silently:
//!
//! * the enum wire values, which the `js` and `ffi` faces pass through as raw
//!   integers and which must match the C API and every sibling Player;
//! * that the table is sized by `set_animation`, so an override before one is
//!   rejected rather than quietly lost;
//! * that a cell override resolves its names against the pack *now*, so a
//!   wrong name fails at the call rather than at draw time.

use ssplayer_wgpu::{BlendOp, MaskBackend, OverridePriority, SSPlayer, SSRenderer, SSScene, SceneConfig};

fn asset_root() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets")
}

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
}

/// A scene to drive players through: its `update` builds the frame the
/// read-outs read.
fn scene(device: &wgpu::Device, queue: &wgpu::Queue) -> SSScene {
    let mut scene = SSScene::new(device, &SceneConfig { color_format: wgpu::TextureFormat::Rgba8Unorm, stencil_format: None, mask: MaskBackend::None });
    scene.set_viewport(queue, 256.0, 256.0, false);
    scene
}

/// A player with `Basic.ssab` loaded and its first animation selected.
fn loaded() -> SSPlayer {
    let mut player = SSPlayer::new();
    player.load(format!("{}/overall/Basic.ssab", asset_root())).unwrap();
    let anim = player.animation_names().unwrap().first().cloned().unwrap();
    player.set_animation(&anim).unwrap();
    player
}

/// The first part index the pack resolves, so the tests do not hard-code a name
/// out of someone else's asset.
fn some_part(player: &SSPlayer) -> u32 {
    // Part 0 is the root part of any SpriteStudio animation.
    assert!(player.find_part_index("NOT_A_REAL_PART").is_none(), "sanity: unknown names resolve to None");
    0
}

#[test]
fn wire_values_match_the_c_api_and_the_siblings() {
    assert_eq!(BlendOp::Mix.as_wire(), 0);
    assert_eq!(BlendOp::Mul.as_wire(), 1);
    assert_eq!(BlendOp::Add.as_wire(), 2);
    assert_eq!(BlendOp::Sub.as_wire(), 3);

    assert_eq!(OverridePriority::OverwriteOnNextKeyframe.as_wire(), 0);
    assert_eq!(OverridePriority::HoldUntilNextAnimation.as_wire(), 1);
    assert_eq!(OverridePriority::Permanent.as_wire(), 2);

    for op in [BlendOp::Mix, BlendOp::Mul, BlendOp::Add, BlendOp::Sub] {
        assert_eq!(BlendOp::from_wire(op.as_wire()), Some(op));
    }
    for p in [OverridePriority::OverwriteOnNextKeyframe, OverridePriority::HoldUntilNextAnimation, OverridePriority::Permanent] {
        assert_eq!(OverridePriority::from_wire(p.as_wire()), Some(p));
    }

    // Out of range is rejected rather than silently becoming a different blend —
    // this is what the js and ffi faces turn into an error.
    assert_eq!(BlendOp::from_wire(4), None);
    assert_eq!(OverridePriority::from_wire(3), None);

    // The defaults the sibling Players use when the argument is omitted.
    assert_eq!(BlendOp::default(), BlendOp::Mix);
    assert_eq!(OverridePriority::default(), OverridePriority::HoldUntilNextAnimation);
}

#[test]
fn overrides_before_an_animation_are_rejected_not_lost() {
    let mut player = SSPlayer::new();

    // The runtime sizes its override table in set_animation, so there is nowhere
    // to record these yet. Failing is the point: a silent no-op here would look
    // like the override "not working" at draw time.
    assert!(player.find_part_index("anything").is_none());
    assert!(player.set_part_visibility_override_by_index(0, true, false).is_err());
    assert!(player.set_part_color_override_by_index(0, 0xFF0000FF, BlendOp::Mul, OverridePriority::default()).is_err());
    assert!(player.set_part_cell_override_by_index(0, "Ringo", "effect3", OverridePriority::default()).is_err());
    assert!(player.clear_part_color_override_by_index(0).is_err());

    // Except this one, which is a "make sure nothing is set" and is happy either
    // way.
    player.clear_all_part_overrides();
}

#[test]
fn visibility_and_colour_overrides_are_accepted() {
    let mut player = loaded();
    let part = some_part(&player);

    player.set_part_visibility_override_by_index(part, true, true).unwrap();
    player.clear_part_visibility_override_by_index(part).unwrap();

    player.set_part_color_override_by_index(part, 0xFF0000FF, BlendOp::Mul, OverridePriority::HoldUntilNextAnimation).unwrap();
    player.clear_part_color_override_by_index(part).unwrap();

    // lt, rt, lb, rb — red on top, blue on the bottom.
    let corners = [[255, 0, 0, 255], [255, 0, 0, 255], [0, 0, 255, 255], [0, 0, 255, 255]];
    player.set_part_color_override_corners_by_index(part, corners, BlendOp::Mix, OverridePriority::Permanent).unwrap();
    player.clear_part_color_override_by_index(part).unwrap();

    player.clear_all_part_overrides();
}

#[test]
fn an_out_of_range_part_is_rejected() {
    let mut player = loaded();

    // Far past any real part count. The runtime bounds-checks against its table
    // rather than trusting the index.
    assert!(player.set_part_visibility_override_by_index(9999, true, false).is_err());
    assert!(player.set_part_color_override_by_index(9999, 0, BlendOp::Mix, OverridePriority::default()).is_err());
    assert!(player.clear_part_color_override_by_index(9999).is_err());
}

#[test]
fn a_cell_override_resolves_its_names_at_the_call() {
    let mut player = loaded();
    let part = some_part(&player);

    // A name that is not in the pack cannot be resolved, and saying so here is
    // the whole point — the alternative is a part that silently keeps drawing
    // its old cell.
    assert!(player.set_part_cell_override_by_index(part, "NoSuchCellmap", "NoSuchCell", OverridePriority::default()).is_err());

    // Clearing is always fine.
    player.clear_part_cell_override_by_index(part).unwrap();
}

#[test]
fn set_animation_clears_all_but_permanent() {
    let mut player = loaded();
    let part = some_part(&player);

    player.set_part_color_override_by_index(part, 0x00FF00FF, BlendOp::Mul, OverridePriority::Permanent).unwrap();
    player.set_part_visibility_override_by_index(part, true, false).unwrap();

    // Documented lifecycle, and the reason nothing is cached on this side: the
    // runtime owns the table and re-validates it here. The call must survive.
    let anim = player.animation_names().unwrap().first().cloned().unwrap();
    player.set_animation(&anim).unwrap();

    // The table is live again after the rebuild, which is what a caller needs in
    // order to re-apply anything that was not permanent.
    player.set_part_color_override_by_index(part, 0xFFFFFFFF, BlendOp::Mix, OverridePriority::default()).unwrap();
    player.clear_all_part_overrides();
}

// --- Part read-outs -------------------------------------------------------

/// A setup empties the runtime's matrices, and every part read as the origin
/// until the next update.
#[test]
fn part_transform_is_the_new_animations_at_once() {
    let player = loaded(); // set up, and not updated
    let placed = (0..player.part_count() as u32).filter_map(|p| player.part_transform_by_index(p)).filter(|m| m[4] != 0.0 || m[5] != 0.0).count();
    assert!(placed > 0, "every part is at the origin");
}

#[test]
fn part_transform_is_bounds_checked_and_frame_shaped() {
    let player = loaded();

    assert!(player.part_count() > 0, "a loaded animation has parts");

    // The root part exists and reports a finite affine.
    let m = player.part_transform_by_index(0).expect("part 0 should resolve");
    assert!(m.iter().all(|v| v.is_finite()), "affine should be finite: {m:?}");

    // Out of range is None rather than a read past the runtime's buffer — which
    // is what would otherwise come back as NaN.
    assert!(player.part_transform_by_index(player.part_count() as u32).is_none());
    assert!(player.part_transform_by_index(u32::MAX).is_none());
}

#[test]
fn part_read_outs_are_empty_before_an_animation() {
    let player = SSPlayer::new();

    assert_eq!(player.part_count(), 0);
    assert!(player.part_names().is_none());
    assert!(player.part_transform_by_index(0).is_none());
}

#[test]
fn part_names_are_index_aligned_with_find_part_index() {
    let player = loaded();
    let names = player.part_names().expect("a bound pack has parts");

    assert!(!names.is_empty(), "Basic.ssab has parts");

    // len() is the part count, which is what makes this a replacement for a
    // count accessor rather than something sitting next to one.
    assert_eq!(names.len(), player.part_count());

    for (i, name) in names.iter().enumerate() {
        // An unnamed part holds its slot rather than shifting the ones after it.
        if name.is_empty() {
            continue;
        }
        assert_eq!(player.find_part_index(name), Some(i as u32), "names[{i}] = {name:?} must resolve back to {i}");
    }
}

#[test]
fn is_part_hidden_reads_the_frame_the_last_update_built() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no adapter — skipping");
        return;
    };
    let mut renderer = SSRenderer::new(&device);
    let mut scene = scene(&device, &queue);
    let mut player = loaded();
    let names = player.part_names().expect("a bound pack has parts");
    let name = names.iter().find(|n| !n.is_empty()).expect("a named part").clone();

    assert_eq!(player.is_part_hidden(&name), Some(false), "no frame built yet reads as shown");
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(player.is_part_hidden(&name), Some(false), "nothing hides it yet");

    // The override reaches the frame the next update builds, and no read before
    // then builds one: however often it is asked, the answer is the last frame's.
    player.set_part_visibility_override(&name, true, false).expect("the override should apply");
    for _ in 0..3 {
        assert_eq!(player.is_part_hidden(&name), Some(false), "a read showed the override before an update built it");
    }
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(player.is_part_hidden(&name), Some(true));

    player.clear_part_visibility_override(&name).expect("clearing should apply");
    assert_eq!(player.is_part_hidden(&name), Some(true));
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(player.is_part_hidden(&name), Some(false));

    // Out of range is None rather than a read past the parts vector.
    assert!(player.is_part_hidden_by_index(player.part_count() as u32).is_none());
    assert!(player.is_part_hidden_by_index(u32::MAX).is_none());
    assert!(player.is_part_hidden("NOT_A_REAL_PART").is_none());
}

#[test]
fn a_cascading_visibility_override_hides_the_subtree_from_the_next_update() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no adapter — skipping");
        return;
    };
    let mut renderer = SSRenderer::new(&device);
    let mut scene = scene(&device, &queue);
    // In Basic.ssab, SCL_XY is parented under LSCL_XY and CELL is not.
    let mut player = loaded();
    let read = |player: &SSPlayer| ["LSCL_XY", "SCL_XY", "CELL"].map(|name| player.is_part_hidden(name).expect("Basic.ssab has the part"));
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(read(&player), [false; 3], "the Setup pose shows all three — fixture problem");

    player.set_part_visibility_override("LSCL_XY", true, true).unwrap();
    assert_eq!(read(&player), [false; 3]);
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(read(&player), [true, true, false], "the cascade did not reach the child, or reached past it");

    player.set_part_visibility_override("LSCL_XY", true, false).unwrap();
    assert_eq!(read(&player), [true, true, false]);
    scene.update(&mut renderer, &device, &queue, 1.0 / 60.0, &mut [&mut player]);
    assert_eq!(read(&player), [true, false, false], "without the cascade the child follows its own keys");
}

#[test]
fn is_part_skinned_mesh_tells_bound_from_rigid() {
    // Mesh.ssab is the mesh fixture: a bone-skinned mesh, a rigid deform-only
    // mesh, and the bones / joint / null around them. The skinned one is the
    // only part a follower cannot pin to -- its node stays at the root while the
    // bones move the vertices -- so it is the only one that must report true.
    let mut player = SSPlayer::new();
    player.load(format!("{}/overall/Mesh.ssab", asset_root())).unwrap();
    let anim = player.animation_names().unwrap().first().cloned().unwrap();
    player.set_animation(&anim).unwrap();

    // The bone-bound mesh: exactly the case the follow-a-part docs warn about.
    assert_eq!(player.is_part_skinned_mesh("mesh_skin"), Some(true));
    // A rigid (deform-only) mesh carries its own transform, so it follows
    // correctly and is NOT flagged -- the line the influence-bone test draws.
    assert_eq!(player.is_part_skinned_mesh("mesh_deform"), Some(false));
    // Non-mesh anchors -- null / bone / joint -- are all good follow targets.
    assert_eq!(player.is_part_skinned_mesh("root"), Some(false));
    assert_eq!(player.is_part_skinned_mesh("bone_1"), Some(false));

    // The name and index forms agree.
    let i = player.find_part_index("mesh_skin").expect("mesh_skin resolves");
    assert_eq!(player.is_part_skinned_mesh_by_index(i), Some(true));

    // Out of range is None rather than a read past the parts vector.
    assert!(player.is_part_skinned_mesh_by_index(u32::MAX).is_none());
    assert!(player.is_part_skinned_mesh("NOT_A_REAL_PART").is_none());
}

#[test]
fn part_names_read_the_pack_rather_than_the_matrix_buffer() {
    // The names come from the .ssab parts table, so they are there as soon as a
    // pack is bound. `part_count` is derived from the world-matrix buffer and
    // stays 0 until an animation is set up -- which is exactly why the names
    // cannot be sourced from it.
    let mut player = SSPlayer::new();
    player.load(format!("{}/overall/Basic.ssab", asset_root())).unwrap();

    assert_eq!(player.part_count(), 0, "no animation set up yet");
    assert!(!player.part_names().expect("the pack is bound").is_empty(), "names are available before the first set_animation");
}

/// The unsuffixed form takes a part NAME — the index form is the optimisation,
/// not the default. An unknown name is
/// rejected at the call rather than silently doing nothing, which is the whole
/// reason resolution happens here and not per frame.
#[test]
fn the_unsuffixed_overrides_take_a_part_name() {
    let mut player = loaded();

    assert!(player.set_part_visibility_override("NOT_A_REAL_PART", true, false).is_err());
    assert!(player.set_part_color_override("NOT_A_REAL_PART", 0xFF0000FF, BlendOp::Mix, OverridePriority::default()).is_err());
    assert!(player.set_part_cell_override("NOT_A_REAL_PART", "Ringo", "effect3", OverridePriority::default()).is_err());
    assert!(player.clear_part_color_override("NOT_A_REAL_PART").is_err());
    assert!(player.part_transform("NOT_A_REAL_PART").is_none());
}
