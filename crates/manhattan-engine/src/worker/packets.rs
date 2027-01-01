//! What the server says: play packets, the Fleet's messages and the locks.

use super::*;

/// The overworld's place in the server's list of clocks (the End's is the next).
const OVERWORLD_CLOCK: i64 = 0;

/// The game time, and the total ticks of each clock by its id. They come in any order: with the End's first a world was at
/// midday for the bots while it was night, none went to bed, and nine died on the way to the S1 End Portal in 6 minutes.
fn read_clocks(mut b: &[u8]) -> Option<(i64, Vec<(i64, i64)>)> {
    let game = i64::from_be_bytes(b.get(..8)?.try_into().ok()?);
    b = &b[8..];
    let mut clocks = Vec::new();
    for _ in 0..num(&mut b).unwrap_or(0) {
        let (Ok(id), Ok(t)) = (num(&mut b), crate::wire::read_varlong_u64(&mut b)) else {
            break;
        };
        clocks.push((id as i64, t as i64));
        // (partial tick and rate, two floats)
        let Some(rest) = b.get(8..) else { break };
        b = rest;
    }
    Some((game, clocks))
}

impl WorkerState {
    pub(super) fn update_snapshot_active(&mut self, snapshot: &Value) {
        if let Some(jobs) = snapshot["jobs"].as_array() {
            let any_active = jobs
                .iter()
                .any(|j| matches!(j["status"].as_str(), Some("ACTIVE") | Some("PAUSED")));
            if any_active {
                self.seen_active_job = true;
            }
            self.server_has_active_jobs = any_active;
        }
    }

    pub(super) fn apply_locks(&mut self, locks: Protection) {
        self.lock_boxes = locks.to_locks(&self.work_world.server);
        self.locks = locks;
        self.set_kept_boxes();
        if let (Some(pb), Some(lease)) = (&self.pending_break, &self.active_lease) {
            if !lease.assignment.permits(
                &self.work_world,
                &lease.chunk_key,
                lease.lease_epoch,
                now_ms(),
                Action::Break,
                pb.pos.0,
                pb.pos.1,
                pb.pos.2,
                &self.lock_boxes,
            ) {
                self.pending_break = None;
                self.stepper.clear_path();
            }
        }
    }

    /// Locked land and the project's protected areas: nothing is dug or placed there, on the way to work either.
    pub(super) fn set_kept_boxes(&mut self) {
        // between two sections the last job's areas still hold: the bots fetch tools at the base then
        let hash = self
            .active_lease
            .as_ref()
            .map(|l| &l.project_hash)
            .or(self.base.as_ref().map(|(h, _)| h));
        let Some(project) = hash.and_then(|h| self.project_cache.get(h)) else {
            self.world.kept_boxes.clear();
            return;
        };
        let here = &self.work_world;
        let locked = self
            .lock_boxes
            .iter()
            .filter(|l| &l.world == here)
            .map(|l| Box3 {
                y: i32::MIN,
                top: i32::MAX,
                ..l.footprint
            });
        let protected = project
            .places
            .protected_areas
            .values()
            .flatten()
            .map(|b| Box3::from_bounds(*b));
        self.world.kept_boxes = locked.chain(protected).collect();
    }

    pub(super) async fn handle_fleet_envelope(
        &mut self,
        tx_wire: &mut WireWriter,
        msg: Value,
    ) -> Result<()> {
        ensure!(msg["v"] == 5, "unexpected Fleet protocol");
        let msg_type = msg["type"].as_str().unwrap_or("");
        let body = &msg["body"];
        match msg_type {
            PACKET_CHUNK => {
                if let Some(full) = self.reassembler.accept_value("server", body)? {
                    let inner: Value = serde_json::from_str(&full)?;
                    return Box::pin(self.handle_fleet_envelope(tx_wire, inner)).await;
                }
            }
            MSG_WELCOME => {
                let welcome: WelcomeBody = serde_json::from_value(body.clone())?;
                ensure!(welcome.is_compatible(), "incompatible Fleet welcome");
                if !welcome.world_id.trim().is_empty() {
                    self.work_world =
                        WorkWorld::new(welcome.world_id.clone(), "minecraft:overworld")?;
                }
                self.apply_locks(welcome.locks);
                self.update_snapshot_active(&welcome.snapshot);
                if welcome.pending {
                    tx_wire
                        .send_fleet(&phase_ack_msg(self.locks.revision))
                        .await?;
                }
                self.welcome = true;
                self.emit(BotEvent::FleetWelcome {
                    world_id: self.work_world.server.clone(),
                    active_jobs: usize::from(self.server_has_active_jobs),
                });
            }
            "phase_sync" => {
                let locks: Protection = serde_json::from_value(body["locks"].clone())?;
                self.apply_locks(locks);
                tx_wire
                    .send_fleet(&phase_ack_msg(self.locks.revision))
                    .await?;
            }
            "fleet_snapshot" => {
                self.update_snapshot_active(body);
            }
            "work_lease" => {
                let grant: WorkGrant = serde_json::from_value(body.clone())?;
                if let Some(cid) = &grant.claim_id {
                    if self.pending_claim.as_deref() == Some(cid.as_str()) {
                        self.pending_claim = None;
                    }
                } else {
                    self.pending_claim = None;
                }
                if grant.idle {
                    self.idle_streak += 1;
                    self.emit(BotEvent::Idle);
                    return Ok(());
                }
                self.idle_streak = 0;
                self.seen_active_job = true;
                self.server_has_active_jobs = true;

                let job_id = grant.job_id.context("work_lease missing jobId")?;
                let chunk_key = grant.chunk_key.context("work_lease missing chunkKey")?;
                let project_hash = grant.project_hash.unwrap_or_default();
                if let Some(pjson) = grant.project_json {
                    let proj: Project = serde_json::from_str(&pjson)
                        .context("failed to parse projectJson from work_lease")?;
                    if !project_hash.is_empty() {
                        note_areas(&project_hash, &proj);
                        self.project_cache.insert(project_hash.clone(), proj);
                    }
                }
                if !project_hash.is_empty() {
                    self.last_project_hash = Some(project_hash.clone());
                }
                let proj = self
                    .project_cache
                    .get(&project_hash)
                    .with_context(|| format!("missing cached project for hash {project_hash}"))?;
                let new_project = self.base.as_ref().is_none_or(|(h, _)| *h != project_hash);
                if new_project {
                    let plan = BasePlan::from_project(proj);
                    crate::ledger::emit(
                        json!({"event":"base_plan","worker":self.name,"tools":plan.tools.0.len() + plan.tools.1.len(),
                               "scaffold":plan.scaffold.0.len() + plan.scaffold.1.len(),"dump":plan.dump.0.len() + plan.dump.1.len(),
                               "want":plan.want,"keep":plan.keep}),
                    );
                    if plan.restock && !plan.has_tools() {
                        self.emit(BotEvent::Log(
                            "This job has no tool chest or supply area: the bot gets no tools or food"
                                .into(),
                        ));
                    }
                    self.base = Some((project_hash.clone(), std::sync::Arc::new(plan)));
                }
                // work this Engine cannot do is handed back FAILED (an error here ended the worker)
                let mut refuse = None;
                // (a tunnel section's third number is no layer: its boxes come with the grant)
                let plain = match &grant.tunnel {
                    Some(_) => chunk_key
                        .rsplit_once(',')
                        .map_or(chunk_key.as_str(), |k| k.0),
                    None => chunk_key.as_str(),
                };
                let mut work = resolve_section_work(proj, plain).unwrap_or_else(|e| {
                    refuse = Some(format!("{e:#}"));
                    SectionWork::default()
                });
                if let Some(t) = &grant.tunnel {
                    work.boxes = t.boxes.iter().map(|b| Box3::from_bounds(*b)).collect();
                    if let Some((_, base)) = &mut self.base {
                        // light keeps the monsters out: torches come along from the base by default
                        if !base.want.iter().any(|(k, _)| k == "torch") {
                            std::sync::Arc::make_mut(base)
                                .want
                                .push(("torch".into(), 64));
                        }
                    }
                }
                let mut kind_upper = work.kind.to_ascii_uppercase();
                // (a section of a strip mine is dug like one of a tunnel; without the grant it is refused below)
                if kind_upper == "STRIP_MINE"
                    && grant.tunnel.as_ref().is_some_and(|t| !t.route.is_empty())
                {
                    kind_upper = "CLEAR_AREA".into();
                }
                if refuse.is_none()
                    && !matches!(
                        kind_upper.as_str(),
                        "CLEAR_AREA"
                            | "CLEAR_TREES"
                            | "FILL_WATER"
                            | "MINE"
                            | "FLOOD"
                            | "DRAIN"
                            | "SCHEM_BUILD"
                            | "DUMP"
                            | "RESTOCK"
                            | "SCRIPT"
                    )
                {
                    refuse = Some(format!(
                        "Engine workers do not know the task kind {}",
                        work.kind
                    ));
                }
                self.world.basins = if kind_upper == "FLOOD" {
                    work.area_boxes.clone()
                } else {
                    Vec::new()
                };
                let assignment = Assignment {
                    world: self.work_world.clone(),
                    id: chunk_key.clone(),
                    revision: grant.lease_epoch,
                    expires_ms: grant.lease_expires_at_ms,
                    actions: [Action::Break, Action::Place].into_iter().collect(),
                    allowed: work.boxes.clone(),
                    excluded: Vec::new(),
                };
                crate::ledger::emit(
                    json!({"event":"lease_claimed","worker":self.name,"jobId":job_id,"chunkKey":chunk_key,"epoch":grant.lease_epoch}),
                );
                self.emit(BotEvent::LeaseClaimed {
                    job_id: job_id.clone(),
                    chunk_key: chunk_key.clone(),
                });
                self.world.work_boxes = Some(work.boxes.clone());
                // (a bot that had only filled so far knew no way out of the pit: it went up a pillar to the rim's height, three
                // off the rim, and down again until its trip timed out)
                if matches!(kind_upper.as_str(), "CLEAR_AREA" | "FILL_WATER") {
                    // (a tunnel has its own ways in and out, see `tunnel`)
                    self.set_way_area(if grant.tunnel.is_some() {
                        Vec::new()
                    } else {
                        work.area_boxes.clone()
                    });
                }
                self.world.foreign = other_areas(&work.boxes);
                let tunnel = grant.tunnel.as_ref().map(tunnel::TunnelWork::new);
                if let Some(t) = &tunnel {
                    self.world.dig_only = Some(t.area().to_vec());
                    self.left_tunnel = Some((t.area().to_vec(), self.tick_num));
                } else if let Some((area, since)) = &mut self.left_tunnel {
                    *since = self.tick_num;
                    self.world.dig_only = Some(area.iter().chain(&work.boxes).copied().collect());
                }
                // (the wait for work is no time stuck: a bot dug down on the spot the moment it got its next section)
                self.moved_at = (self.pose.xyz, self.tick_num);
                self.chase = None;
                self.target_since = None;
                self.hand_on_own_blocks();
                if kind_upper == "CLEAR_AREA" {
                    fill::note_digging(&work.boxes);
                }
                self.active_lease = Some(ActiveLease {
                    job_id,
                    project_hash,
                    chunk_key,
                    kind: kind_upper,
                    lease_epoch: grant.lease_epoch,
                    assignment,
                    boxes: work.boxes,
                    skipped: HashSet::new(),
                    plug_given_up: HashSet::new(),
                    plug_chase: None,
                    spared: HashMap::new(),
                    own_since: None,
                    aim: None,
                    near: false,
                    heading: None,
                    plugged_out: HashSet::new(),
                    started_tick: self.tick_num,
                    held_skip_tick: 0,
                    progress_tick: 0,
                    travel_best: (f64::MAX, self.tick_num),
                    travelling: false,
                    block: work.block,
                    mine_blocks: work.mine_blocks,
                    job: jobs::JobState::new(
                        refuse,
                        work.placement,
                        &work.schem_mode,
                        work.area_boxes,
                    )
                    .with_fluids(&work.kind.to_ascii_uppercase(), work.params.get("fluids"))
                    .with_caves(work.params.get("caves")),
                    collect: Collect::default(),
                    tunnel,
                });
                self.world.kept_names = work
                    .preserve
                    .iter()
                    .map(|n| n.trim().trim_start_matches("minecraft:").to_owned())
                    .filter(|n| !n.is_empty())
                    .collect();
                if new_project {
                    self.world.built = None;
                }
                self.world.let_out = false;
                self.job_need.clear();
                self.last_load = self.first_load();
                self.set_kept_boxes();
                self.pending_break = None;
                self.path_target = None;
                self.stepper.clear_path();
            }
            "lease_renewal" => {
                let job = body["job"].as_str().unwrap_or("");
                let key = body["key"].as_str().unwrap_or("");
                let epoch = body["epoch"].as_i64().unwrap_or(0);
                let expires = body["expires"].as_i64().unwrap_or(0);
                if let Some(lease) = &mut self.active_lease {
                    if lease.job_id == job && lease.chunk_key == key && lease.lease_epoch == epoch {
                        lease.assignment.expires_ms = expires;
                    }
                }
            }
            "report_ack" => {
                let msg_id = body["msgId"].as_str().unwrap_or("");
                if self
                    .pending_report
                    .as_ref()
                    .is_some_and(|r| r.msg_id == msg_id)
                {
                    let accepted = body["accepted"].as_bool().unwrap_or(false);
                    let chunk_key = body["chunkKey"].as_str().unwrap_or("");
                    crate::ledger::emit(
                        json!({"event":"chunk_done","worker":self.name,"chunkKey":chunk_key,"accepted":accepted}),
                    );
                    if accepted {
                        self.completed_chunks += 1;
                        self.emit(BotEvent::ChunkDone {
                            chunk_key: chunk_key.to_owned(),
                            completed: self.completed_chunks,
                        });
                    }
                    self.section_over = self.tick_num;
                    let claim = self.pending_report.take().and_then(|r| r.claim_id);
                    // The next section comes with a report that was applied, no other: it asks for one itself then. (Two bots
                    // whose leases ran out while the server stood still for 28 s got no work again, for two jobs)
                    if (!accepted || body["duplicate"].as_bool().unwrap_or(false))
                        && claim.is_some()
                        && self.pending_claim == claim
                    {
                        self.pending_claim = None;
                    }
                }
            }
            "worker_command" => {
                if body["action"].as_str() == Some("stop") {
                    self.hand_on_own_blocks();
                    self.active_lease = None;
                    self.pending_break = None;
                    self.path_target = None;
                    self.stepper.clear_path();
                    self.emit(BotEvent::Log("Received Fleet stop command".into()));
                }
            }
            "error" => {
                bail!("Fleet error: {}", body);
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn handle_server_packet(
        &mut self,
        tx_wire: &mut WireWriter,
        packet: Vec<u8>,
    ) -> Result<()> {
        self.heard_tick = self.tick_num;
        let _t = crate::prof::PACKET.time();
        let mut b = packet.as_slice();
        let id = num(&mut b)?;
        crate::prof::packet_in(id as usize, packet.len());
        match id {
            CB_CHUNK_BATCH_FINISHED => {
                self.chunk_batches += 1;
                tx_wire
                    .send(SB_CHUNK_BATCH_RECEIVED, &8f32.to_be_bytes())
                    .await?;
            }
            CB_BLOCK_CHANGED_ACK => {
                let seq = num(&mut b)? as i32;
                self.acked_seq = self.acked_seq.max(seq);
                self.acked_tick = self.tick_num;
                self.lead.answered(seq);
                for g in self.gone_ahead.iter_mut().filter(|g| g.seq <= seq) {
                    g.acked.get_or_insert(self.tick_num);
                }
                if seq >= self.eat_seq {
                    self.eat_acked.get_or_insert(self.tick_num);
                }
                self.settle_placements(seq);
            }
            CB_BLOCK_UPDATE => {
                let (pos, state) = self.world.apply_block_update(b)?;
                self.gone_ahead.retain(|g| g.pos != pos);
                for p in self.pending_places.iter_mut().filter(|p| p.target == pos) {
                    p.ahead_of = None;
                    self.told_seq = self.told_seq.max(p.seq);
                }
                if registry::block_info(state).is_air()
                    && self.pending_break.as_ref().is_some_and(|pb| pb.pos == pos)
                {
                    let had_fall = self
                        .pending_break
                        .as_ref()
                        .is_some_and(|pb| pb.had_falling_above);
                    self.pending_break = None;
                    if had_fall {
                        self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
                    }
                    if let Some(s) = &mut self.active_suite {
                        if matches!(s.steps.front(), Some(SuiteStep::MineBlocks { .. }))
                            && !s.mined_positions.contains(&pos)
                        {
                            s.mined_positions.push(pos);
                        }
                    }
                }
            }
            CB_SECTION_BLOCKS_UPDATE => {
                let updated = self.world.apply_section_blocks_update(b)?;
                self.gone_ahead.retain(|g| !updated.contains(&g.pos));
                self.pending_places
                    .iter_mut()
                    .filter(|p| updated.contains(&p.target))
                    .for_each(|p| p.ahead_of = None);
                if self
                    .pending_break
                    .as_ref()
                    .is_some_and(|pb| self.world.is_air(pb.pos.0, pb.pos.1, pb.pos.2))
                {
                    let pb_pos = self.pending_break.as_ref().unwrap().pos;
                    let had_fall = self
                        .pending_break
                        .as_ref()
                        .is_some_and(|pb| pb.had_falling_above);
                    self.pending_break = None;
                    if had_fall {
                        self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
                    }
                    if let Some(s) = &mut self.active_suite {
                        if matches!(s.steps.front(), Some(SuiteStep::MineBlocks { .. }))
                            && !s.mined_positions.contains(&pb_pos)
                        {
                            s.mined_positions.push(pb_pos);
                        }
                    }
                }
            }
            CB_FORGET_LEVEL_CHUNK => {
                self.world.apply_forget_chunk(b)?;
            }
            CB_OPEN_SCREEN => {
                let _ = self.inv.apply_open_screen(b);
            }
            CB_CONTAINER_CLOSE => {
                let _ = self.inv.apply_container_close(b);
            }
            CB_CONTAINER_SET_CONTENT => {
                let before = self.inv.writes();
                let _ = self.inv.apply_set_content(b);
                self.count_under_way(before);
            }
            CB_CONTAINER_SET_SLOT => {
                let before = self.inv.writes();
                let _ = self.inv.apply_set_slot(b);
                self.count_under_way(before);
            }
            CB_SET_PLAYER_INVENTORY => {
                let before = self.inv.writes();
                let _ = self.inv.apply_set_player_inventory(b);
                self.count_under_way(before);
            }
            CB_UPDATE_MOB_EFFECT => {
                let _ = self.inv.apply_update_mob_effect(self.entity_id, b);
            }
            CB_REMOVE_MOB_EFFECT => {
                let _ = self.inv.apply_remove_mob_effect(self.entity_id, b);
            }
            CB_CUSTOM_PAYLOAD => {
                let chan = text(&mut b)?;
                if chan == CHANNEL {
                    let msg: Value = serde_json::from_str(text(&mut b)?)?;
                    self.handle_fleet_envelope(tx_wire, msg).await?;
                } else if chan == SUITE_CHANNEL {
                    let payload = text(&mut b)?;
                    self.handle_suite_message(tx_wire, payload).await?;
                }
            }
            CB_DISCONNECT => {
                let [x, y, z] = self.pose.xyz;
                let mut below = Vec::new();
                for (dx, dz) in [(-0.3, -0.3), (-0.3, 0.3), (0.3, -0.3), (0.3, 0.3)] {
                    let c = (
                        (x + dx).floor() as i32,
                        (y - 0.5).floor() as i32,
                        (z + dz).floor() as i32,
                    );
                    let back = self
                        .put_back
                        .iter()
                        .rev()
                        .find(|b| b.0 == c)
                        .map(|b| self.tick_num - b.1);
                    below.push(json!([c, self.world.block_name(c.0, c.1, c.2), {"put_back": back, "own": self.world.own_placed.contains(&c),
                        "placing": self.pending_places.iter().any(|p| p.target == c)}]));
                }
                let reason = disconnect_reason(b);
                crate::ledger::emit(
                    json!({"event":"disconnected","worker":self.name,"reason":reason,"tick":self.tick_num,"pos":self.pose.xyz,"below":below,
                    "ground":self.stepper.on_ground,"held":self.held_ticks,"lead":self.lead.blocks(),"next":self.stepper.waypoints.front(),
                    "vy":self.stepper.vy,"moves":self.moves}),
                );
                bail!("play disconnect: {reason}")
            }
            CB_KEEP_ALIVE => {
                ensure!(b.len() == 8, "invalid keepalive");
                tx_wire.send(SB_KEEP_ALIVE, b).await?;
            }
            CB_LEVEL_CHUNK_WITH_LIGHT => {
                ensure!(b.len() > 8, "truncated chunk");
                let _t = crate::prof::CHUNK.time();
                self.world.apply_chunk_packet(b)?;
                self.chunk_seen = true;
            }
            CB_LOGIN => {
                self.joined = true;
                if let Ok(eid) = decode_login_entity_id(b) {
                    self.entity_id = eid;
                }
                let reg_bytes = [CHANNEL.as_bytes(), &[0u8], SUITE_CHANNEL.as_bytes()].concat();
                tx_wire
                    .send(
                        SB_CUSTOM_PAYLOAD,
                        &[string("minecraft:register"), reg_bytes].concat(),
                    )
                    .await?;
                let mode_str = match self.mode {
                    EngineMode::Worker => "WORKER",
                    EngineMode::JoinOnly => "OBSERVER",
                };
                tx_wire.send_fleet(&hello_msg(mode_str, &self.tags)).await?;
            }
            CB_PING => tx_wire.send(SB_PONG, b).await?,
            CB_PLAYER_POSITION => {
                let before = self.pose.xyz;
                // one a tick: at a join the server refused the answer itself and teleported again, at once, 3487 times a bot
                // within a second (it waits for the newest one only)
                let accept = self.pose.teleport(b)?;
                if self.accept_tick == Some(self.tick_num) {
                    self.late_accept = Some(accept);
                } else {
                    self.accept_tick = Some(self.tick_num);
                    tx_wire.send(SB_ACCEPT_TELEPORTATION, &accept).await?;
                }
                if self.trace && self.teleports % 50 == 5 {
                    crate::ledger::emit(
                        json!({"event":"teleport","worker":self.name,"before":before,"after":self.pose.xyz,
                            "sent":self.sent_pos,"n":self.teleports}),
                    );
                }
                self.positioned = true;
                self.teleports += 1;
                self.lead = Lead::default();
                // a move refused: on only when the server has ended the tick. It measures every move of a tick from
                // where the tick began, so off again at once is refused again: 64 bots on a server with ticks of
                // seconds were refused 1500 moves in 10 s and took 13 minutes for a job of one.
                if self.sent_pos.is_some() && stride() > 0.0 {
                    self.lead.gone = MAX_LEAD + 1.0;
                    self.mark_position(tx_wire).await?;
                }
                self.sent_pos = None;
                self.stepper.reset();
                self.stepper.sense(self.pose.xyz, &self.world);
                self.stepper.careful = 20;
                self.pending_break = None;
                self.path_target = None;
                self.last_pos = Some(self.pose.xyz);
                self.emit(BotEvent::Position {
                    x: self.pose.xyz[0],
                    y: self.pose.xyz[1],
                    z: self.pose.xyz[2],
                });
            }
            CB_RESPAWN => {
                // said again after every death: until then, or for 3 s, the server ignores where the player goes. A bot
                // that walked off at once was put back, or kicked for floating where the server still had it
                if self.loaded {
                    tx_wire.send(SB_PLAYER_LOADED, &[]).await?;
                }
                self.pending_places.clear();
                self.sent_pos = None;
                self.stepper.reset();
                self.entities.clear();
                self.inv.open_container = None;
                self.air_supply = 300;
                self.pending_break = None;
                self.path_target = None;
            }
            CB_ADD_ENTITY => {
                let _ = self.entities.apply_add_entity(b);
            }
            CB_REMOVE_ENTITIES => {
                let _ = self.entities.apply_remove_entities(b);
            }
            CB_TAKE_ITEM_ENTITY => {
                let _ = self.entities.apply_take_item_entity(b);
            }
            CB_MOVE_ENTITY_POS => {
                let _ = self.entities.apply_move_entity(b);
            }
            CB_MOVE_ENTITY_POS_ROT => {
                let _ = self.entities.apply_move_entity(b);
            }
            CB_SET_PASSENGERS => {
                let _ = self.entities.apply_set_passengers(b);
            }
            CB_ENTITY_POSITION_SYNC => {
                let _ = self.entities.apply_position_sync(b);
            }
            CB_TELEPORT_ENTITY => {
                let _ = self.entities.apply_teleport_entity(b);
            }
            CB_SET_ENTITY_DATA => {
                let _ = self.entities.apply_set_entity_data(
                    self.entity_id,
                    b,
                    &mut self.air_supply,
                    &mut self.living_flags,
                );
            }
            CB_EXPLODE if self.trace_clicks => {
                let at = [
                    crate::wire::read_f64(&mut b)?,
                    crate::wire::read_f64(&mut b)?,
                    crate::wire::read_f64(&mut b)?,
                ];
                crate::ledger::emit(json!({"event":"explosion","worker":self.name,"at":at}));
            }
            CB_DAMAGE_EVENT => {
                let id = crate::wire::read_varint_i32(&mut b)?;
                let _kind = num(&mut b)?;
                let cause = crate::wire::read_varint_i32(&mut b)? - 1;
                let direct = crate::wire::read_varint_i32(&mut b)? - 1;
                if self.fight.is_some_and(|f| f.0 == id) {
                    self.shots_since_hit = 0;
                }
                if let Some(b) = self.bout.as_mut().filter(|b| b.id == id) {
                    b.mob_hurt = Some(self.tick_num);
                }
                if id == self.entity_id {
                    let by = [cause, direct]
                        .into_iter()
                        .find_map(|i| self.entities.by_id.get(&i).filter(|e| e.is_hostile));
                    if let Some(m) = by {
                        self.hurt_by = Some((m.id, self.tick_num));
                    }
                    crate::ledger::emit(
                        json!({"event":"hurt","worker":self.name,"by":by.map(|m| m.name),"health":self.health,
                               "kind":_kind,"cause":cause,"direct":direct,
                               "pos":self.pose.xyz,"dist":by.map(|m| ((m.xyz[0]-self.pose.xyz[0]).powi(2)
                               +(m.xyz[1]-self.pose.xyz[1]).powi(2)+(m.xyz[2]-self.pose.xyz[2]).powi(2)).sqrt())}),
                    );
                }
            }
            CB_SET_HEALTH => {
                let before = self.health;
                self.health = read_f32(&mut b)?;
                if let Some(f) = &mut self.bout {
                    f.health_lost += (before - self.health).max(0.0);
                }
                self.food = num(&mut b)? as i32;
                self.emit(BotEvent::Health {
                    health: self.health,
                    food: self.food,
                });
                if self.health <= 0.0 {
                    if let Some(s) = &mut self.active_suite {
                        s.deaths += 1;
                    }
                    let by = self
                        .hurt_by
                        .and_then(|(i, _)| self.entities.by_id.get(&i))
                        .map(|m| m.name);
                    crate::ledger::emit(
                        json!({"event":"death","worker":self.name,"by":by,"pos":self.pose.xyz}),
                    );
                    // (the server gives its section to another bot within a second)
                    self.hand_on_own_blocks();
                    self.end_bout("died");
                    self.world.note_death(
                        self.pose.xyz[0].floor() as i32,
                        self.pose.xyz[2].floor() as i32,
                    );
                    // the respawn point is clicked again: in a 4-bot run 27 of 32 deaths ended at the world
                    // spawn, 120 blocks from the base, so the first click had not held for most of them
                    // back to the section's drops after it, or they stay where they lie
                    let at = self.pose.block_pos();
                    let there = |b: &Box3| {
                        (b.x - 8..=b.east + 8).contains(&at.0)
                            && (b.z - 8..=b.south + 8).contains(&at.2)
                    };
                    if let Some(l) = self.active_lease.as_mut().filter(|l| {
                        l.kind == "CLEAR_AREA" && l.tunnel.is_none() && l.boxes.iter().any(there)
                    }) {
                        l.collect.back = Some((at, 0));
                    }
                    self.mine_died();
                    self.spawn_bed = None;
                    self.hurt_by = None;
                    self.fight = None;
                    self.bow_draw = None;
                    self.emit(BotEvent::Log("Respawning after death".into()));
                    self.shield_up = false;
                    tx_wire.send(SB_CLIENT_COMMAND, &var(0)).await?;
                }
            }
            CB_SET_TIME => {
                if let Some((game, clocks)) = read_clocks(b) {
                    self.game_time = game;
                    if self.clock.is_none() {
                        crate::ledger::emit(
                            json!({"event":"clock","worker":self.name,"clocks":clocks}),
                        );
                    }
                    if let Some((_, t)) = clocks.iter().find(|(id, _)| *id == OVERWORLD_CLOCK) {
                        self.clock = Some((*t, self.tick_num));
                    }
                }
            }
            CB_SET_HELD_SLOT => {
                let _ = self.inv.apply_set_held_slot(b);
                self.held_slot = i16::from(self.inv.held_hotbar);
            }
            _ => {}
        }

        if self.positioned && self.chunk_seen && self.joined && !self.loaded {
            tx_wire.send(SB_PLAYER_LOADED, &[]).await?;
            self.loaded = true;
            self.loaded_at = Some(Instant::now());
            self.emit(BotEvent::Connected);
            crate::ledger::emit(json!({"event":"ready","worker":self.name,"chunk":true}));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_clock_is_read_with_its_id_in_any_order() {
        let long = |mut v: u64| {
            let mut o = Vec::new();
            while v > 127 {
                o.push((v & 127) as u8 | 128);
                v >>= 7;
            }
            o.push(v as u8);
            o
        };
        let mut b = 673_077_363_i64.to_be_bytes().to_vec();
        b.push(2);
        for (id, t) in [(1_u8, 189_679_936), (0, 1_013_678_035)] {
            b.push(id);
            b.extend(long(t));
            b.extend([0; 8]);
        }
        // as long as the packet of the real world
        assert_eq!(b.len(), 36);
        assert_eq!(
            read_clocks(&b),
            Some((673_077_363, vec![(1, 189_679_936), (0, 1_013_678_035)]))
        );
        assert_eq!(read_clocks(&b[..8]), Some((673_077_363, vec![])));
        assert_eq!(read_clocks(&b[..5]), None);
    }
}
