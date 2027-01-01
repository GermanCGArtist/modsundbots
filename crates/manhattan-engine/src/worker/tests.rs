pub(super) fn a_bot(name: &str) -> WorkerState {
    let cfg = BotRunConfig {
        host: "localhost".into(),
        port: 25565,
        identity: BotIdentity::Offline {
            username: name.into(),
        },
        mode: Default::default(),
        tags: Vec::new(),
    };
    WorkerState::new(name, &cfg, None, mpsc::unbounded_channel().0)
}

fn kicked(host: &str) -> WorkerState {
    let cfg = BotRunConfig {
        host: host.into(),
        port: 25565,
        identity: BotIdentity::Offline {
            username: "KickedBot".into(),
        },
        mode: Default::default(),
        tags: Vec::new(),
    };
    WorkerState::new("KickedBot", &cfg, None, mpsc::unbounded_channel().0)
}

#[test]
fn a_bot_that_was_kicked_knows_its_own_blocks_again() {
    let mut before = kicked("one.example");
    before.world.own_placed.insert((8, 1, 2));
    drop(before);
    // on another server the same spot is not its block
    let mut elsewhere = kicked("two.example");
    elsewhere.take_back_own_blocks();
    assert!(elsewhere.world.own_placed.is_empty());
    let mut back = kicked("one.example");
    back.take_back_own_blocks();
    assert!(back.world.own_placed.contains(&(8, 1, 2)));
    // one that finished leaves nothing to know
    back.done = true;
    drop(back);
    let mut next = kicked("one.example");
    next.take_back_own_blocks();
    assert!(next.world.own_placed.is_empty());
}

#[test]
fn counts_only_the_moves_the_server_has_not_answered() {
    let mut l = Lead::default();
    for i in 1..=9 {
        l.gone += 1.0;
        l.marked(i, i as u64);
    }
    assert!(l.blocks() > MAX_LEAD);
    l.answered(6);
    assert_eq!(l.blocks(), 3.0);
    l.answered(20);
    assert_eq!(l.blocks(), 0.0);
    assert!(l.oldest().is_none());
}

#[test]
fn an_answer_that_comes_late_still_counts() {
    let mut l = Lead {
        gone: 9.0,
        ..Lead::default()
    };
    l.marked(1, 10);
    l.marked(2, 200);
    l.answered(1);
    assert_eq!(l.blocks(), 0.0);
}

#[test]
fn a_body_swims_among_water_plants() {
    for (name, wet) in [
        ("water", true),
        ("tall_seagrass", true),
        ("kelp_plant", true),
        ("sea_pickle", false),
        ("lava", false),
        ("short_grass", false),
    ] {
        let info = (0..40_000)
            .map(registry::block_info)
            .find(|b| b.name == name)
            .unwrap();
        assert_eq!(info.is_wet(), wet, "{name}");
    }
}

#[test]
fn a_missing_shovel_is_fetched_when_that_is_quicker() {
    // a section of dirt by hand, 14 ticks a block more than with a shovel
    assert!(trip_pays(1500 * 14, 150.0));
    // a few blocks, or chests far away
    assert!(!trip_pays(60 * 14, 150.0));
    assert!(!trip_pays(1500 * 14, 2000.0));
}

#[test]
fn a_sword_counts_for_cobwebs() {
    let web = crate::registry::find_block_by_name("cobweb")
        .unwrap()
        .start_id;
    let dirt = crate::registry::find_block_by_name("dirt")
        .unwrap()
        .start_id;
    let sword = crate::registry::find_item_by_name("iron_sword").unwrap().id;
    let ticks = |state, tool| crate::registry::break_ticks(state, tool, 0, None, None, true, false);
    assert!(ticks(web, None) >= 400 && ticks(web, Some(sword)) <= 10);
    assert_eq!(ticks(dirt, None), ticks(dirt, Some(sword)));
}

#[test]
fn its_own_pillar_is_cleared_last() {
    let own: HashSet<_> = [(0, 60, 0)].into();
    let (pillar, left) = ((0, 60, 0, 1), (3, 68, 0, 1));
    assert_eq!(without_own(vec![pillar, left], &own), vec![left]);
    assert_eq!(without_own(vec![pillar], &own), vec![pillar]);
}

#[test]
fn it_stays_with_a_bed_until_it_has_tried_it() {
    let (a, b, c) = ([0, 64, 0], [3, 64, 0], [9, 64, 0]);
    // a tried: b is next, and stays next when the walk there makes c the nearer one
    assert_eq!(next_bed(&[a, b, c], &[a], None), b);
    assert_eq!(next_bed(&[c, b, a], &[a], Some(b)), b);
    assert_eq!(next_bed(&[b, a, c], &[a, b], None), c);
    // the bed it was on its way to is gone
    assert_eq!(next_bed(&[a, c], &[a], Some(b)), c);
}

#[test]
fn a_sections_drops_are_the_ones_in_it_and_right_beside_it() {
    let b = Box3::from_bounds([0, 60, 0, 15, 69, 15]);
    for at in [[8.5, 64.0, 8.5], [-1.5, 60.0, 8.0], [17.9, 57.1, 15.0]] {
        assert!(drop_belongs(&b, at), "{at:?}");
    }
    for at in [[-2.1, 60.0, 8.0], [8.0, 55.9, 8.0], [8.0, 60.0, 18.1]] {
        assert!(!drop_belongs(&b, at), "{at:?}");
    }
}

/// The stop came a tick too early for the server: it goes out again once that has answered, and not for good.
#[test]
fn a_stop_that_broke_nothing_goes_out_again() {
    let mut pb = PendingBreak {
        hurried: true,
        pos: (0, 0, 0),
        started_tick: 0,
        expected_ticks: 98,
        last_swing_tick: 0,
        stop_sent: false,
        again: (0, 0),
        game: 1000,
        seq: 7,
        retries: 0,
        had_falling_above: false,
    };
    assert!(
        !blocks::stop_again(&pb, 98, 200, 7, 1060),
        "not stopped yet"
    );
    (pb.stop_sent, pb.again) = (true, (0, 98));
    assert!(!blocks::stop_again(&pb, 98, 200, 6, 1060), "no answer yet");
    assert!(
        !blocks::stop_again(&pb, 98, 100, 7, 1060),
        "the news of the broken block may be on its way"
    );
    assert!(blocks::stop_again(&pb, 98, 101, 7, 1060));
    pb.again = (9, 180);
    assert!(
        blocks::stop_again(&pb, 98, 200, 7, 1180),
        "the server is not through with it"
    );
    assert!(
        !blocks::stop_again(&pb, 98, 200, 7, 1190),
        "it has done them all: anew"
    );
    pb.again = (9, 380);
    assert!(
        !blocks::stop_again(&pb, 98, 400, 7, 1000),
        "its clock stands still: not for good"
    );
    // a short one is begun anew at once
    pb.again = (1, 13);
    assert!(blocks::stop_again(&pb, 10, 20, 7, 1000) && !blocks::stop_again(&pb, 10, 30, 7, 1000));
}

#[test]
fn hurried_digs_stop_when_the_server_takes_them() {
    // (ticks passed + 1) * progress >= 0.7, and not a tick earlier
    for p in [0.95f32, 0.755, 0.7, 0.69, 0.35, 0.1778, 0.05, 0.004] {
        let t = hurried_ticks(p);
        assert!((t + 1) as f32 * p >= 0.6999, "{p}: {t}");
        assert!(t == 0 || (t as f32) * p < 0.7001, "{p}: {t}");
    }
    assert_eq!(hurried_ticks(0.755), 0);
    assert_eq!(hurried_ticks(0.1778), 3);
}

#[test]
fn near_segment_sees_a_bot_in_the_line_of_fire() {
    assert!(!super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [0.3, 0.0, 1.0],
        1.3
    ));
    assert!(super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        1.3
    ));
    assert!(super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [5.0, 1.0, 0.0],
        1.3
    ));
    assert!(!super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [5.0, 2.0, 0.0],
        1.3
    ));
    assert!(!super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        1.3
    ));
    assert!(!super::near_segment(
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [12.0, 0.0, 0.0],
        1.3
    ));
}

#[test]
fn bow_pitch_aims_a_little_up_far_away_and_steeply_up_at_the_rim() {
    let flat = super::bow_pitch(15.0, 0.0).unwrap();
    assert!(flat < 0.0 && flat > -6.0, "{flat}");
    let rim = super::bow_pitch(8.0, 8.0).unwrap();
    assert!(rim < -40.0 && rim > -80.0, "{rim}");
    let below = super::bow_pitch(6.0, -6.0).unwrap();
    assert!(below > 30.0, "{below}");
    assert!(super::bow_pitch(200.0, 30.0).is_none());
}

#[test]
fn counts_the_blocks_a_bridge_takes() {
    let mut world = world_with_floor();
    world.set_block(2, -50, 5, 1);
    assert_eq!(blocks_to_cross(&world, (2, -49, 5), [20, -49, 5]), Some(18));
    assert_eq!(blocks_to_cross(&world, (2, -49, 5), [5, -49, 8]), Some(6));
    world.set_block(9, -50, 5, 1);
    assert_eq!(blocks_to_cross(&world, (2, -49, 5), [20, -49, 5]), Some(6));
    assert_eq!(blocks_to_cross(&world, (2, -49, 5), [2, -49, 60]), None);
    assert_eq!(blocks_to_cross(&world, (2, -60, 5), [20, -60, 5]), Some(0));
}

use super::*;
use crate::world::{ChunkColumn, SectionStorage};

pub(super) fn world_with_floor() -> World {
    let mut world = World::default();
    for cx in 0..=1 {
        for cz in 0..=1 {
            let mut sections = vec![SectionStorage::Uniform(0); 24];
            let mut arr = Box::new([0u32; 4096]);
            for lz in 0..16 {
                for lx in 0..16 {
                    arr[(3 << 8) | (lz << 4) | lx] = 1;
                }
            }
            sections[0] = SectionStorage::Blocks(arr);
            world.chunks.insert(
                (cx, cz),
                ChunkColumn {
                    min_y: -64,
                    sections,
                },
            );
        }
    }
    world
}

#[test]
fn a_source_is_plugged_before_the_water_that_runs_from_it() {
    let mut world = world_with_floor();
    let water = crate::registry::find_block_by_name("water")
        .unwrap()
        .start_id;
    let floor = -61;
    let (source, flow) = ((6, floor + 1, 6), (1, floor + 1, 1));
    world.set_block(source.0, source.1, source.2, water);
    world.set_block(flow.0, flow.1, flow.2, water + 3);
    let b = Box3 {
        x: 0,
        y: floor + 1,
        z: 0,
        east: 7,
        top: floor + 4,
        south: 7,
    };
    let mut pose = Pose::default();
    pose.xyz = [0.5, f64::from(floor + 1), 0.5];
    let pick =
        |near| super::pick_lease_plug_cell(&world, &[b], &HashSet::new(), &pose, None, near, true);
    assert_eq!(pick(false), Some(source));
    assert_eq!(pick(true), Some(flow));
}

#[test]
fn running_water_is_followed_to_its_source_outside_the_job() {
    let mut world = world_with_floor();
    let water = crate::registry::find_block_by_name("water")
        .unwrap()
        .start_id;
    let y = -60;
    // the job ends at x 5, the source lies at x 9 and runs in; another at x 12 runs nowhere near
    for x in 4..9 {
        world.set_block(x, y, 4, water + (9 - x) as u32);
    }
    world.set_block(9, y, 4, water);
    world.set_block(12, y, 12, water);
    let b = Box3 {
        x: 0,
        y,
        z: 0,
        east: 5,
        top: y + 3,
        south: 7,
    };
    let mut pose = Pose::default();
    pose.xyz = [4.5, f64::from(y), 3.5];
    let mut given_up = HashSet::new();
    let pick = |w: &World, g: &HashSet<_>, near| {
        super::pick_lease_plug_cell(w, &[b], g, &pose, None, near, true)
    };
    assert_eq!(pick(&world, &given_up, false), Some((9, y, 4)));
    assert!(
        pick(&world, &given_up, true).is_some_and(|c| c.0 <= 6),
        "at hand only: no walk to it"
    );
    // not on kept land, not in the area of another job
    let there = Box3 {
        x: 9,
        y,
        z: 4,
        east: 9,
        top: y,
        south: 4,
    };
    world.kept_boxes = vec![there];
    assert!(
        pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
        "protected"
    );
    world.kept_boxes.clear();
    world.foreign = vec![there];
    assert!(
        pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
        "another job"
    );
    world.foreign.clear();
    // the section has had its share of blocks out there
    let c = super::pick_lease_plug_cell(&world, &[b], &given_up, &pose, None, false, false);
    assert!(c.is_some_and(|c| c.0 <= 6), "no more upstream");
    given_up.insert((9, y, 4));
    assert!(
        pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
        "out of reach: what runs in"
    );
}

#[test]
fn gravel_that_came_down_on_the_bot_is_dug_first() {
    let mut world = world_with_floor();
    let id = |n: &str| crate::registry::find_block_by_name(n).unwrap().start_id;
    assert_eq!(super::buried_in(&world, [4.5, -60.0, 4.5]), None);
    world.set_block(4, -61, 4, id("gravel"));
    assert_eq!(super::buried_in(&world, [4.5, -60.0, 4.5]), None);
    world.set_block(4, -60, 4, id("gravel"));
    assert_eq!(
        super::buried_in(&world, [4.5, -60.0, 4.5]),
        Some((4, -60, 4))
    );
    world.set_block(4, -59, 4, id("sand"));
    assert_eq!(
        super::buried_in(&world, [4.5, -60.0, 4.5]),
        Some((4, -59, 4))
    );
    // (a stair or a path it stands in is no burial)
    world.set_block(5, -60, 4, id("stone"));
    assert_eq!(super::buried_in(&world, [5.5, -60.0, 4.5]), None);
}

#[test]
fn the_water_it_stands_in_does_not_hold_the_bot() {
    let mut world = world_with_floor();
    let id = |n: &str| crate::registry::find_block_by_name(n).unwrap().start_id;
    let (me, side) = ((4, -60, 4), (5, -60, 4));
    world.set_block(4, -60, 4, id("water"));
    world.set_block(5, -60, 4, id("stone"));
    assert!(super::only_own_water(&world, me, side));
    // not the floor, not with other water behind it, never with lava
    assert!(!super::only_own_water(&world, me, (4, -61, 4)));
    world.set_block(6, -60, 4, id("water"));
    assert!(!super::only_own_water(&world, me, side));
    world.set_block(6, -60, 4, 0);
    world.set_block(4, -60, 4, id("lava"));
    assert!(!super::only_own_water(&world, me, side));
}

/// What a bot does on a one-block ledge high over the ground, on its way west with bridging off: the block it placed.
async fn off_the_ledge(blocks: bool, change: impl FnOnce(&mut World)) -> Option<(i32, i32, i32)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let _server = listener.accept().await.unwrap();
    let mut wire = super::WireWriter {
        compression: None,
        enc: None,
        tx: client.into_split().1,
    };
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    let mut bot = super::WorkerState::new(
        "ledge",
        &super::BotRunConfig {
            host: "localhost".into(),
            port: 25565,
            identity: super::BotIdentity::Offline {
                username: "ledge".into(),
            },
            mode: Default::default(),
            tags: Vec::new(),
        },
        None,
        tokio::sync::mpsc::unbounded_channel().0,
    );
    bot.world = world_with_floor();
    bot.world.set_block(4, -21, 4, stone);
    bot.world.set_block(4, -18, 4, stone);
    change(&mut bot.world);
    bot.pose.xyz = [4.5, -20.0, 4.5];
    bot.stepper.on_ground = true;
    bot.health = 20.0;
    if blocks {
        let item_id = crate::registry::find_item_by_name("cobblestone")
            .unwrap()
            .id;
        bot.inv.slots[36] = Some(crate::inventory::SlotItem {
            item_id,
            count: 8,
            efficiency: 0,
        });
    }
    bot.unstick_toward(&mut wire, [1, -20, 4], false, false)
        .await
        .unwrap();
    assert!(bot.pending_places.len() <= 1);
    bot.pending_places.first().map(|p| p.target)
}

#[tokio::test]
async fn a_ledge_gets_a_floor_block_only_with_no_other_way_off() {
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    let floor = (3, -21, 4);
    assert_eq!(off_the_ledge(true, |_| {}).await, Some(floor));
    // a floor two under the step, a drop it survives, ground close under its own block: no block
    assert_eq!(
        off_the_ledge(true, |w| {
            w.set_block(3, -23, 4, stone);
        })
        .await,
        None
    );
    assert_eq!(
        off_the_ledge(true, |w| {
            w.set_block(3, -30, 4, stone);
        })
        .await,
        None
    );
    assert_eq!(
        off_the_ledge(true, |w| {
            w.set_block(4, -23, 4, stone);
        })
        .await,
        None
    );
    // never on protected or locked land, and none without blocks
    let kept = Box3 {
        x: 3,
        y: -64,
        z: 4,
        east: 3,
        top: 300,
        south: 4,
    };
    assert_eq!(
        off_the_ledge(true, |w| w.kept_boxes = vec![kept]).await,
        None
    );
    assert_eq!(off_the_ledge(false, |_| {}).await, None);
}

#[test]
fn a_wall_beside_the_job_is_climbed_not_cut() {
    let mut world = world_with_floor();
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    for x in 5..=12 {
        for y in -60..=-56 {
            world.set_block(x, y, 4, stone);
        }
    }
    let (here, target) = ((4, -60, 4), (10, -57, 4));
    let job = [Box3 {
        x: 9,
        y: -60,
        z: 4,
        east: 12,
        top: -56,
        south: 4,
    }];
    assert_eq!(
        super::travel::over_the_wall(&world, &job, here, target, false),
        Some(-55)
    );
    // its own section is dug, and a target as high as the bot is no reason to climb
    let own = [Box3 { x: 5, ..job[0] }];
    assert_eq!(
        super::travel::over_the_wall(&world, &own, here, target, false),
        None
    );
    assert_eq!(
        super::travel::over_the_wall(&world, &job, here, (10, -59, 4), false),
        None
    );
    assert_eq!(
        super::travel::over_the_wall(&world, &job, (4, -57, 4), target, true),
        Some(-55),
        "begun, it goes to the top"
    );
    world.set_block(4, -60, 4, stone);
    assert_eq!(
        super::travel::over_the_wall(&world, &job, here, target, false),
        Some(-55),
        "in the air over a block just set"
    );
    // no way up under a roof
    world.set_block(4, -56, 4, stone);
    assert_eq!(
        super::travel::over_the_wall(&world, &job, here, target, false),
        None
    );
}

#[test]
fn from_a_wall_beside_the_job_it_steps_off_into_it() {
    let mut world = world_with_floor();
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    for y in -60..=-56 {
        world.set_block(8, y, 4, stone);
    }
    let job = [Box3 {
        x: 9,
        y: -60,
        z: 4,
        east: 12,
        top: -56,
        south: 4,
    }];
    let (here, target) = ((8, -55, 4), [12, -60, 4]);
    assert_eq!(
        super::travel::step_off_wall(&world, &job, here, target),
        Some((9, -60, 4))
    );
    // not off the outer side, not onto a block still there on top, not from its own section
    assert_eq!(
        super::travel::step_off_wall(&world, &[Box3 { x: 10, ..job[0] }], here, target),
        None
    );
    assert_eq!(
        super::travel::step_off_wall(&world, &[Box3 { x: 8, ..job[0] }], here, target),
        None
    );
    world.set_block(9, -56, 4, stone);
    assert_eq!(
        super::travel::step_off_wall(&world, &job, here, target),
        None
    );
}

#[test]
fn from_a_hole_in_the_roof_no_block_down_in_the_tunnel_is_dug() {
    let mut world = world_with_floor();
    world.roof = Some((0..=4).map(|z| ((4, z), (-60, -57))).collect());
    let own =
        |on_ground, target| super::blocks::own_from_roof(&world, (4, -56, 2), on_ground, target);
    // afloat in the hole: nothing in the tunnel, under it or beside it
    assert!(!own(false, (4, -57, 2)));
    assert!(!own(false, (4, -60, 3)));
    // its blocks in the roof and beside the tunnel, and the one it stands on
    assert!(own(false, (4, -56, 3)));
    assert!(own(false, (6, -58, 2)));
    assert!(own(true, (4, -57, 2)));
    assert!(!own(true, (4, -58, 3)));
}

#[test]
fn a_step_up_behind_a_block_is_shut() {
    let mut world = world_with_floor();
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    let (here, feet) = ((4, -60, 4), (5, -60, 4));
    assert_eq!(super::step_up_shut(&world, here, feet), None);
    world.set_block(5, -60, 4, stone);
    assert_eq!(super::step_up_shut(&world, here, feet), None);
    world.set_block(5, -59, 4, stone);
    assert_eq!(super::step_up_shut(&world, here, feet), Some((5, -59, 4)));
}

#[test]
fn drops_beyond_a_wall_are_no_walk_away() {
    let mut world = world_with_floor();
    let stone = crate::registry::find_block_by_name("stone")
        .unwrap()
        .start_id;
    let y = -60;
    let cells: HashSet<_> = [(12, y, 4), (13, y, 5)].into_iter().collect();
    assert!(super::way_to_any(&world, (4, y, 4), &cells));
    for a in 1..=7 {
        for h in 0..3 {
            for (x, z) in [(1, a), (7, a), (a, 1), (a, 7)] {
                world.set_block(x, y + h, z, stone);
            }
        }
    }
    assert!(!super::way_to_any(&world, (4, y, 4), &cells));
}

#[test]
fn the_way_out_of_a_pool_ends_on_dry_ground() {
    let mut world = world_with_floor();
    let water = crate::registry::find_block_by_name("water")
        .unwrap()
        .start_id;
    let y = -60;
    for x in 6..10 {
        for z in 0..8 {
            world.set_block(x, y, z, water);
        }
    }
    let b = Box3 {
        x: 0,
        y,
        z: 0,
        east: 4,
        top: y + 3,
        south: 7,
    };
    let way = super::shore_path(&world, &[b], (8, y, 4)).unwrap();
    let &(x, _, z) = way.last().unwrap();
    assert!(
        !world.is_fluid(x, y, z) && world.is_solid(x, y - 1, z),
        "{way:?}"
    );
}

#[test]
fn a_sea_beside_the_job_is_not_dammed() {
    let mut world = world_with_floor();
    let water = crate::registry::find_block_by_name("water")
        .unwrap()
        .start_id;
    let y = -60;
    // a shore 14 long and 4 deep that runs in over 3 blocks
    for z in 0..14 {
        for h in 0..4 {
            for x in 5..9 {
                world.set_block(x, y + h, z, water + (9 - x) as u32);
            }
            for x in 9..14 {
                world.set_block(x, y + h, z, water);
            }
        }
    }
    let b = Box3 {
        x: 0,
        y,
        z: 0,
        east: 5,
        top: y + 3,
        south: 13,
    };
    let mut pose = Pose::default();
    pose.xyz = [4.5, f64::from(y), 3.5];
    let c = super::pick_lease_plug_cell(&world, &[b], &HashSet::new(), &pose, None, false, true);
    assert!(c.is_some_and(|c| c.0 <= 6), "{c:?}");
}

#[test]
fn plugging_outside_the_job_digs_only_in_the_job() {
    let mut world = world_with_floor();
    let b = Box3 {
        x: 0,
        y: -61,
        z: 0,
        east: 5,
        top: -58,
        south: 7,
    };
    assert!(!world.is_kept(7, -61, 4));
    world.plug_only = Some(vec![b]);
    assert!(world.is_kept(7, -61, 4) && !world.is_kept(5, -61, 4));
}

#[test]
fn the_areas_of_other_jobs_are_known() {
    let at = |x: i32| Box3 {
        x,
        y: 0,
        z: 900_000,
        east: x + 9,
        top: 9,
        south: 900_009,
    };
    super::job_areas()
        .lock()
        .unwrap()
        .insert("own".into(), vec![vec![at(0), at(10)], vec![at(40)]]);
    super::job_areas()
        .lock()
        .unwrap()
        .insert("other".into(), vec![vec![at(60)]]);
    let mut x: Vec<i32> = super::other_areas(&[at(0)])
        .iter()
        .filter(|b| b.z == 900_000)
        .map(|b| b.x)
        .collect();
    x.sort_unstable();
    assert_eq!(x, [40, 60]);
}

#[test]
fn skips_fluid_adjacent_in_unsealed_mode_and_finds_plug_in_seal_mode() {
    let mut world = world_with_floor();
    let stone = registry::find_block_by_name("stone").unwrap().start_id;
    let water = registry::find_block_by_name("water").unwrap().start_id;
    for x in 4..=6 {
        world.set_block(x, -60, 4, stone);
    }
    world.set_block(7, -60, 4, water);
    let boxes = vec![Box3 {
        x: 4,
        y: -60,
        z: 4,
        east: 6,
        top: -60,
        south: 4,
    }];
    let pose = Pose {
        xyz: [3.5, -60.0, 4.5],
        angles: [0.0, 0.0],
    };
    let skipped = HashSet::new();
    let t1 = pick_clear_target(
        &world,
        &boxes,
        &[],
        None,
        &skipped,
        &pose,
        false,
        None,
        &|_| true,
        true,
    );
    assert_ne!(t1, Some((6, -60, 4)));

    world.set_block(4, -60, 4, 0);
    world.set_block(5, -60, 4, 0);
    assert_eq!(
        pick_clear_target(
            &world,
            &boxes,
            &[],
            None,
            &skipped,
            &pose,
            false,
            None,
            &|_| true,
            true
        ),
        None
    );
    assert_eq!(
        pick_seal_plug_cell(&world, &boxes, &[], &HashSet::new(), &pose),
        Some((7, -60, 4))
    );
}

#[test]
fn a_log_on_the_way_stays_the_target_until_one_is_in_reach() {
    let mut world = world_with_floor();
    let log = registry::find_block_by_name("spruce_log").unwrap().start_id;
    world.set_block(0, -60, 5, log);
    world.set_block(12, -60, 5, log);
    let boxes = vec![Box3 {
        x: 0,
        y: -60,
        z: 0,
        east: 15,
        top: -55,
        south: 10,
    }];
    let at = |x: f64| Pose {
        xyz: [x, -60.0, 5.5],
        angles: [0.0, 0.0],
    };
    let pick = |x: f64, stick| pick_tree_log_target(&world, &boxes, &HashSet::new(), &at(x), stick);
    assert_eq!(pick(6.0, None), Some((0, -60, 5)));
    assert_eq!(pick(6.0, Some((12, -60, 5))), Some((12, -60, 5)));
    assert_eq!(pick(2.0, Some((12, -60, 5))), Some((0, -60, 5)));
}

#[test]
fn fill_water_prioritizes_supported_sources() {
    let mut world = world_with_floor();
    let water = registry::find_block_by_name("water").unwrap().start_id;
    world.set_block(5, -60, 5, water);
    world.set_block(6, -60, 5, water + 1);
    let boxes = vec![Box3 {
        x: 5,
        y: -60,
        z: 5,
        east: 6,
        top: -60,
        south: 5,
    }];
    let pose = Pose {
        xyz: [6.5, -60.0, 5.5],
        angles: [0.0, 0.0],
    };
    assert_eq!(
        pick_fill_fluid_cell(&world, &boxes, &pose, None),
        Some((5, -60, 5))
    );
}

#[test]
fn pillar_target_tracks_air_above_floor_during_jump() {
    let mut world = world_with_floor();
    let mut pose = Pose {
        xyz: [5.5, -60.0, 5.5],
        angles: [0.0, 0.0],
    };
    assert_eq!(
        pillar_target_cell(&world, pose.block_pos().1, 5, 5),
        (5, -60, 5)
    );

    let mut stepper = Stepper::default();
    stepper.on_ground = true;
    stepper.trigger_jump();
    let mut placed_at = None;
    for _ in 0..8 {
        stepper.tick(&mut pose, &world);
        let cell = pillar_target_cell(&world, pose.block_pos().1, 5, 5);
        assert_eq!(cell, (5, -60, 5));
        if pose.xyz[1] >= f64::from(cell.1 + 1) + 0.02 {
            placed_at = Some(cell);
            world.set_block(cell.0, cell.1, cell.2, 1);
            break;
        }
    }
    assert_eq!(placed_at, Some((5, -60, 5)));
}

#[test]
fn schem_place_picks_bottom_supported_cell_first() {
    let mut world = world_with_floor();
    let mut inv = Inventory::default();
    let stone_item = registry::find_item_by_name("stone").unwrap().id;
    inv.slots[36] = Some(crate::inventory::SlotItem {
        item_id: stone_item,
        count: 64,
        efficiency: 0,
    });
    let blocks = vec![
        SchemCell {
            x: 5,
            y: -59,
            z: 5,
            block: "stone".into(),
        },
        SchemCell {
            x: 5,
            y: -60,
            z: 5,
            block: "stone".into(),
        },
    ];
    let pose = Pose {
        xyz: [3.5, -60.0, 5.5],
        angles: [0.0, 0.0],
    };
    let (cell, has_sup) = pick_schem_place_target(&world, &blocks, &inv, &pose, true).unwrap();
    assert!(has_sup);
    assert_eq!((cell.x, cell.y, cell.z), (5, -60, 5));

    let stone_block = registry::find_block_by_name("stone").unwrap().start_id;
    world.set_block(5, -60, 5, stone_block);
    let (cell2, has_sup2) = pick_schem_place_target(&world, &blocks, &inv, &pose, true).unwrap();
    assert!(has_sup2);
    assert_eq!((cell2.x, cell2.y, cell2.z), (5, -59, 5));
}

#[test]
fn a_chest_is_dug_only_in_the_sections_boxes() {
    let mut world = world_with_floor();
    for (x, name) in [(5, "chest"), (6, "barrel"), (7, "stone")] {
        world.set_block(
            x,
            -60,
            5,
            registry::find_block_by_name(name).unwrap().start_id,
        );
    }
    assert!(!world.is_unbreakable(5, -60, 5));
    world.work_boxes = Some(vec![Box3::new(20, -60, 20, 30, -60, 30).unwrap()]);
    assert!(
        world.is_unbreakable(5, -60, 5)
            && world.is_unbreakable(6, -60, 5)
            && !world.is_unbreakable(7, -60, 5)
    );
    world.work_boxes = Some(vec![Box3::new(4, -60, 4, 5, -60, 6).unwrap()]);
    assert!(!world.is_unbreakable(5, -60, 5) && world.is_unbreakable(6, -60, 5));
}

#[test]
fn no_block_goes_where_it_keeps_a_container_shut() {
    let mut world = world_with_floor();
    for (x, name) in [(5, "chest"), (9, "shulker_box"), (13, "barrel")] {
        world.set_block(
            x,
            -60,
            5,
            registry::find_block_by_name(name).unwrap().start_id,
        );
    }
    assert!(!world.would_shut_container(5, -59, 5));
    world.work_boxes = Some(vec![Box3::new(20, -60, 20, 30, -60, 30).unwrap()]);
    assert!(world.would_shut_container(5, -59, 5) && !world.would_shut_container(6, -60, 5));
    assert!(world.would_shut_container(9, -59, 5) && world.would_shut_container(10, -60, 5));
    assert!(!world.would_shut_container(13, -59, 5));
    world.work_boxes = Some(vec![Box3::new(4, -60, 4, 6, -58, 6).unwrap()]);
    assert!(!world.would_shut_container(5, -59, 5));
}

#[test]
fn many_bots_spread_out_at_a_chest() {
    let mut world = world_with_floor();
    let chest = (10, -60, 10);
    world.set_block(
        10,
        -60,
        10,
        registry::find_block_by_name("chest").unwrap().start_id,
    );
    let end = (10, -60, 7);
    let mut at: HashMap<(i32, i32, i32), usize> = HashMap::new();
    for bot in 0..64 {
        let mut c = end;
        for next in way_to_own_place(&world, end, chest, bot) {
            assert_eq!((next.0 - c.0).abs() + (next.2 - c.2).abs(), 1);
            assert!(is_standable(&world, next.0, next.1, next.2));
            c = next;
        }
        *at.entry(c).or_default() += 1;
    }
    assert!(at.values().all(|n| *n <= 3), "{at:?}");
    assert!(way_to_own_place(&world, (20, -60, 20), chest, 5).is_empty());
}

#[test]
fn a_wrong_block_of_a_build_goes_and_a_right_one_stays() {
    let mut world = world_with_floor();
    let id = |n: &str| registry::find_block_by_name(n).unwrap().start_id;
    let blocks = vec![
        SchemCell {
            x: 5,
            y: -60,
            z: 5,
            block: "minecraft:oak_log".into(),
        },
        SchemCell {
            x: 6,
            y: -60,
            z: 5,
            block: "stone".into(),
        },
    ];
    assert!(!not_as_planned(&world, &blocks, (5, -60, 5)));
    world.set_block(5, -60, 5, id("stone"));
    world.set_block(6, -60, 5, id("stone"));
    world.set_block(7, -60, 5, id("stone"));
    assert!(not_as_planned(&world, &blocks, (5, -60, 5)));
    assert!(!not_as_planned(&world, &blocks, (6, -60, 5)));
    assert!(not_as_planned(&world, &blocks, (7, -60, 5)));
}

#[tokio::test]
async fn a_refused_report_leaves_the_bot_free_to_ask_for_work() {
    // accepted: the next section is on its way with it; refused, or known already: it is not
    for (accepted, duplicate, waits) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let _server = listener.accept().await.unwrap();
        let mut wire = super::WireWriter {
            compression: None,
            enc: None,
            tx: client.into_split().1,
        };
        let mut bot = kicked("127.0.0.1");
        bot.pending_claim = Some("refused-1".into());
        bot.pending_report = Some(super::PendingReport {
            msg_id: "m".into(),
            job_id: "job".into(),
            chunk_key: "t/0,0,1".into(),
            outcome: "DONE".into(),
            reason: "cleared".into(),
            lease_epoch: 1,
            claim_id: Some("refused-1".into()),
            known_project_hash: None,
            last_sent: tokio::time::Instant::now(),
        });
        let ack = serde_json::json!({"v":5,"type":"report_ack","body":{"msgId":"m","chunkKey":"t/0,0,1","accepted":accepted,"duplicate":duplicate}});
        bot.handle_fleet_envelope(&mut wire, ack).await.unwrap();
        assert!(bot.pending_report.is_none());
        assert_eq!(
            bot.pending_claim.is_some(),
            waits,
            "accepted {accepted}, duplicate {duplicate}"
        );
    }
}

#[test]
fn a_bot_that_only_jumps_on_the_spot_gives_its_section_back() {
    use super::lease::stands_still;
    let mut still = ([0.0; 3], 0);
    let jump = |t: u32| [4.5, 32.0 + f64::from(t % 12) / 10.0, 4.5];
    let first = (0..20_000).find(|&t| stands_still(&mut still, jump(t), false));
    assert_eq!(first, Some(6001));
    // one that digs, or goes somewhere, does not
    let mut still = ([0.0; 3], 0);
    assert!((0..20_000).all(|t| !stands_still(&mut still, jump(t), t % 1000 == 0)));
    assert!((0..20_000).all(|t| !stands_still(
        &mut still,
        [f64::from(t) * 0.01, 64.0, 0.0],
        false
    )));
}

#[test]
fn a_fill_digs_its_way_only_to_a_section_below_and_close_by() {
    use super::lease::digs_to_section;
    assert!(
        digs_to_section(false, true, 14.0)
            && !digs_to_section(false, false, 14.0)
            && !digs_to_section(false, true, 90.0)
    );
    assert!(digs_to_section(true, false, 90.0));
}

#[test]
fn a_section_about_as_high_is_no_climb() {
    use super::lease::below_here;
    assert!(below_here(21, 23, 40.5) && below_here(21, 63, 90.0));
    assert!(!below_here(100, 20, 40.0) && !below_here(21, 63, 200.0));
}

#[test]
fn drops_out_of_reach_are_not_chased_for_ever() {
    use super::travel::chased_long;
    let mut chase = (0, 0);
    assert!((1000..1600).all(|t| !chased_long(&mut chase, t)));
    assert!(chased_long(&mut chase, 1601));
    // a trip later it may again
    assert!(!chased_long(&mut chase, 3000));
}

#[test]
fn a_fill_knows_how_high_its_section_is() {
    use super::lease::{below_here, fill_middle};
    let b = Box3::from_bounds([2352, 32, 944, 2367, 47, 959]);
    // (the aim goes up and down with the bot)
    assert_eq!(
        fill_middle(&[b], (2359, 49, 951)),
        fill_middle(&[b], (2359, 50, 951))
    );
    assert!(below_here(fill_middle(&[b], (2359, 49, 951)).1, 48, 50.0));
    let high = Box3::from_bounds([2352, 112, 944, 2367, 119, 959]);
    assert!(!below_here(
        fill_middle(&[high], (2359, 33, 951)).1,
        32,
        50.0
    ));
}
