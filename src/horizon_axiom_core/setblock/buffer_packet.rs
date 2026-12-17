// Ported from AxiomPaperPlugin (MIT, Copyright (c) 2023 Moulberry Pty Ltd): packet/impl/SetBlockBufferPacketListener.java,
// operations/SetBlockBufferOperation.java

//! SetBlockBuffer packet (`axiom:set_block_buffer`): whole chunk sections of blocks or biomes.
//! Block buffers are applied by [`SetBlockBufferOperation`], which spreads the work across ticks and loads far
//! chunks asynchronously. Biome buffers are applied at once.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::horizon_axiom_core::buf::{Reader, Writer};
use crate::horizon_axiom_core::buffer::{pack_pos, unpack_pos, BiomeBuffer, BlockBuffer, BufferError, CompressedBlockEntity, LongArrays};
use crate::horizon_axiom_core::fast_hash::{fast_map, FastMap};

use super::dispatch::SendBudget;
use super::host::{BlockPos, ChunkLoadState, ColumnRun, SetBlockHost};
use super::integration;
use super::queue::{OperationQueue, PendingOperation, TickBudget};
use super::{
    can_modify_world, can_use_axiom, uuid_string, SetBlockConfig, SetBlockError, MAX_CHUNK_FUTURES, PERM_BUILD_SECTION,
    PERM_BUILD_NBT,
};

pub const BUFFER_TYPE_BLOCKS: u8 = 0;
/// Ticks a buffer waits for the chunk at the head of its queue to load before it leaves that chunk out. Java waits
/// for ever; here a chunk the game never loads (a refused ticket) would hold every later paste of the dimension.
pub const CHUNK_LOAD_TIMEOUT_TICKS: u32 = 600;
pub const BUFFER_TYPE_BIOMES: u8 = 1;

/// Decoded SetBlockBuffer packet body (after the dimension, the discarded UUID and the type byte).
pub enum BufferPacket {
    Blocks { dim: String, buffer: BlockBuffer, dispatch_sends: i64 },
    Biomes { dim: String, buffer: BiomeBuffer, dispatch_sends: i64 },
}

/// Decode a SetBlockBuffer packet. `empty` is the "no block" state id and `global_bits` the palette bit count.
pub fn parse_buffer_packet(
    r: &mut Reader,
    empty: u32,
    global_bits: u8,
    framing: LongArrays,
) -> Result<BufferPacket, SetBlockError> {
    let dim = r.read_string(32767)?;
    r.read_uuid()?; // discarded, buffers are not associated with a UUID
    let kind = r.read_bytes(1)?[0];
    match kind {
        BUFFER_TYPE_BLOCKS => {
            let buffer = BlockBuffer::load(r, empty, global_bits, framing)?;
            let dispatch_sends = r.read_varint()? as i64;
            Ok(BufferPacket::Blocks { dim, buffer, dispatch_sends })
        }
        BUFFER_TYPE_BIOMES => {
            let buffer = BiomeBuffer::load(r)?;
            let dispatch_sends = r.read_varint()? as i64;
            Ok(BufferPacket::Biomes { dim, buffer, dispatch_sends })
        }
        other => Err(SetBlockError::UnknownBufferType(other)),
    }
}

/// Decode and apply a SetBlockBuffer packet. Java runs this on the server thread via `server.execute`.
/// A failing apply kicks the player (Java `catch (Throwable)`).
pub fn handle_buffer_packet(
    host: &mut dyn SetBlockHost,
    cfg: &SetBlockConfig,
    budget: &mut dyn SendBudget,
    queue: &mut OperationQueue,
    player: u128,
    r: &mut Reader,
) -> Result<(), SetBlockError> {
    let client_protocol = host.client_protocol(player);
    let framing = client_protocol.map_or(LongArrays::Fixed, LongArrays::for_protocol);
    let packet = parse_buffer_packet(r, host.empty_state(), host.client_global_bits(player), framing)?;
    let biomes = matches!(packet, BufferPacket::Biomes { .. });
    let result = match packet {
        BufferPacket::Blocks { dim, mut buffer, dispatch_sends } => {
            // A client on another release sends its own state ids (Java: the ViaVersion-mapped registry).
            if client_protocol.is_some() {
                let empty = host.empty_state();
                buffer.map_states(host.global_bits(), |v| {
                    i32::try_from(v)
                        .ok()
                        .and_then(|id| host.block_state_from_wire(player, id))
                        .unwrap_or(empty)
                });
            }
            apply_block_buffer(host, cfg, budget, queue, player, &dim, buffer, dispatch_sends)
        }
        BufferPacket::Biomes { dim, buffer, dispatch_sends } => {
            apply_biome_buffer(host, cfg, budget, player, &dim, &buffer, dispatch_sends)
        }
    };
    if let Err(e) = result {
        // AxiomPaper's wording, typo included (SetBlockBufferPacketListener: "An error occured while processing ...").
        let what = if biomes { "biome change" } else { "block change" };
        host.kick(player, &format!("An error occured while processing {what}: {e}"));
    }
    Ok(())
}

/// Java `applyBlockBuffer`, minus the `server.execute` hop.
#[allow(clippy::too_many_arguments)]
fn apply_block_buffer(
    host: &mut dyn SetBlockHost,
    cfg: &SetBlockConfig,
    budget: &mut dyn SendBudget,
    queue: &mut OperationQueue,
    player: u128,
    world_key: &str,
    buffer: BlockBuffer,
    dispatch_sends: i64,
) -> Result<(), SetBlockError> {
    if cfg.log_large_block_buffer_changes {
        host.log_info(&format!(
            "Player {} modified {} chunk sections (blocks)",
            uuid_string(player),
            buffer.section_count()
        ));
    }

    if !budget.consume(host, player, buffer.section_count() as i64, dispatch_sends) {
        host.log_info(&format!(
            "block buffer of {} dropped: over the send budget ({} sections)",
            uuid_string(player),
            buffer.section_count()
        ));
        return Ok(());
    }
    if !can_use_axiom(host, player, PERM_BUILD_SECTION) {
        host.log_info(&format!(
            "block buffer of {} dropped: not active or no {PERM_BUILD_SECTION}",
            uuid_string(player)
        ));
        return Ok(());
    }
    let dim = host.player_dimension(player);
    if dim != world_key || !can_modify_world(host, player, &dim) {
        host.log_info(&format!(
            "block buffer of {} dropped: buffer is for {world_key}, the player is in {dim}, or Axiom may not modify the world",
            uuid_string(player)
        ));
        return Ok(());
    }
    host.log_info(&format!(
        "block buffer of {} queued: {} sections in {dim}",
        uuid_string(player),
        buffer.section_count()
    ));

    let allow_nbt = host.has_axiom_permission(player, PERM_BUILD_NBT);
    queue.add(host, &dim, Box::new(SetBlockBufferOperation::new(player, buffer, allow_nbt)))
}

/// Java `applyBiomeBuffer`. Biome changes are written immediately, not queued.
fn apply_biome_buffer(
    host: &mut dyn SetBlockHost,
    cfg: &SetBlockConfig,
    budget: &mut dyn SendBudget,
    player: u128,
    world_key: &str,
    biome: &BiomeBuffer,
    dispatch_sends: i64,
) -> Result<(), SetBlockError> {
    if cfg.log_large_block_buffer_changes {
        host.log_info(&format!(
            "Player {} modified {} chunk sections (biomes)",
            uuid_string(player),
            biome.section_count()
        ));
    }

    if !budget.consume(host, player, biome.section_count() as i64, dispatch_sends) {
        return Ok(());
    }
    if !can_use_axiom(host, player, PERM_BUILD_SECTION) {
        return Ok(());
    }
    let dim = host.player_dimension(player);
    if dim != world_key || !can_modify_world(host, player, &dim) {
        return Ok(());
    }

    let (min_section, max_section) = host.section_y_range(&dim);
    let mut changed: BTreeSet<(i32, i32)> = BTreeSet::new();

    biome.for_each_entry(|qx, qy, qz, key| {
        let cy = qy >> 2;
        if cy < min_section || cy > max_section {
            return;
        }
        if !host.biome_exists(key) {
            return;
        }
        let (cx, cz) = (qx >> 2, qz >> 2);
        if !host.is_chunk_loaded(&dim, cx, cz) {
            return;
        }
        if !integration::can_place_block(&mut *host, player, &dim, ((qx << 2) + 1, (qy << 2) + 1, (qz << 2) + 1)) {
            return;
        }
        host.set_biome_quart(&dim, qx, qy, qz, key);
        changed.insert((cx, cz));
    });

    let mut per_player: BTreeMap<u128, Vec<(i32, i32)>> = BTreeMap::new();
    for &(cx, cz) in &changed {
        host.mark_chunk_unsaved(&dim, cx, cz);
        for p in host.players_tracking_chunk(&dim, cx, cz) {
            per_player.entry(p).or_default().push((cx, cz));
        }
    }
    for (p, chunks) in per_player {
        host.send_chunk_biomes(p, &dim, &chunks);
    }
    Ok(())
}

/// Java `SetBlockBufferOperation`: writes a block buffer chunk by chunk.
pub struct SetBlockBufferOperation {
    executor: u128,
    buffer: BlockBuffer,
    allow_nbt: bool,
    /// Chunks still to start, keyed by Java `ChunkPos.asLong` (natural signed order): `(cx, cz, sections)`.
    pending: BTreeMap<i64, (i32, i32, Vec<(i32, i32, i32)>)>,
    /// Chunks in flight, in order: `(cx, cz, state, sections)`.
    futures: VecDeque<(i32, i32, Fut, Vec<(i32, i32, i32)>)>,
    game_master_warning: bool,
    finished: bool,
    /// Ticks the chunk at the head of `futures` has been loading.
    head_wait: u32,
    /// Counters for the summary line in the log when the operation ends.
    stats: Stats,
}

/// What a block buffer did, for one line in the log.
#[derive(Default)]
struct Stats {
    sections: usize,
    denied_sections: usize,
    chunks_written: usize,
    chunks_skipped_unloaded: usize,
    blocks_visited: usize,
    blocks_changed: u64,
    bulk_refused: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fut {
    /// Loaded chunk outside the load distance, taken as is (Java `completedFuture`).
    Ready,
    /// Started with `request_chunk_load`.
    Loading,
}

/// Java `ChunkPos.asLong`: low 32 bits are x, high 32 bits are z.
fn chunk_key(cx: i32, cz: i32) -> i64 {
    (cx as u32 as i64) | ((cz as u32 as i64) << 32)
}

/// Block entity NBT as the network bytes `load_block_entity_nbt` expects. Fails for unknown dictionaries and
/// broken frames; the caller skips such entities.
fn block_entity_bytes(entity: &CompressedBlockEntity) -> Result<Vec<u8>, BufferError> {
    let nbt = entity.decompress()?;
    let mut w = Writer::new();
    w.write_nbt(&nbt)?;
    Ok(w.into_bytes())
}

impl SetBlockBufferOperation {
    pub fn new(executor: u128, buffer: BlockBuffer, allow_nbt: bool) -> Self {
        let mut pending: BTreeMap<i64, (i32, i32, Vec<(i32, i32, i32)>)> = BTreeMap::new();
        let mut section_total = 0usize;
        for (key, _) in buffer.sections() {
            section_total += 1;
            let (cx, cy, cz) = unpack_pos(key);
            pending.entry(chunk_key(cx, cz)).or_insert_with(|| (cx, cz, Vec::new())).2.push((cx, cy, cz));
        }
        Self {
            executor,
            buffer,
            allow_nbt,
            pending,
            futures: VecDeque::new(),
            game_master_warning: false,
            finished: false,
            head_wait: 0,
            stats: Stats { sections: section_total, ..Stats::default() },
        }
    }

    /// Lets go of the holds of the chunks still loading, when the operation fails.
    fn release_loading(&mut self, host: &mut dyn SetBlockHost, dim: &str) {
        for (cx, cz, fut, _) in self.futures.drain(..) {
            if fut == Fut::Loading {
                host.release_chunk_load(dim, cx, cz);
            }
        }
    }

    /// Start up to `MAX_CHUNK_FUTURES` chunk loads, nearest rules as in Java.
    fn start_futures(&mut self, host: &mut dyn SetBlockHost, dim: &str) {
        let max_distance = host.max_chunk_load_distance(dim);
        let (px, _, pz) = host.player_block_pos(self.executor);
        let (psx, psz) = (px >> 4, pz >> 4);

        while self.futures.len() < MAX_CHUNK_FUTURES {
            let Some((&key, _)) = self.pending.iter().next() else { break };
            let (x, z, sections) = self.pending.remove(&key).expect("key was just seen");

            let distance = (psx - x).abs() + (psz - z).abs();
            if distance < max_distance {
                host.request_chunk_load(dim, x, z);
                self.futures.push_back((x, z, Fut::Loading, sections));
            } else if host.is_chunk_loaded(dim, x, z) {
                self.futures.push_back((x, z, Fut::Ready, sections));
            }
        }
    }

    /// Write one chunk: in one bulk edit when the host has one, block by block otherwise. Returns the blocks of the
    /// buffer it visited, for the per-tick budget.
    fn write_chunk(&mut self, host: &mut dyn SetBlockHost, dim: &str, cx: i32, cz: i32, sections: Vec<(i32, i32, i32)>) -> usize {
        self.stats.chunks_written += 1;
        let visited = match self.write_chunk_bulk(host, dim, &sections) {
            Some(blocks) => blocks,
            None => self.write_chunk_block_by_block(host, dim, cx, cz, sections),
        };
        self.stats.blocks_visited += visited;
        visited
    }

    /// The chunk's blocks as runs up columns in one `write_runs` (AxiomPaper writes the sections directly; the host
    /// queues the light and sends the chunk whole). `None`, with nothing written, when the host has no bulk write.
    fn write_chunk_bulk(&mut self, host: &mut dyn SetBlockHost, dim: &str, sections: &[(i32, i32, i32)]) -> Option<usize> {
        let (min_section, max_section) = host.section_y_range(dim);
        let mut palette: Vec<u32> = Vec::new();
        let mut index: FastMap<u32, u32> = fast_map();
        let mut runs: Vec<ColumnRun> = Vec::new();
        // Positions whose buffer entry carries block entity data: (position, section key, offset, state).
        let mut with_data: Vec<(BlockPos, i64, i16, u32)> = Vec::new();
        let mut blocks = 0usize;
        let empty = self.buffer.empty();

        for &(scx, scy, scz) in sections {
            if scy < min_section || scy > max_section {
                continue;
            }
            let checker = integration::check_section(&mut *host, self.executor, dim, scx, scy, scz);
            if checker.none_allowed() {
                self.stats.denied_sections += 1;
                continue;
            }
            // The section's cells read straight from the buffer, not through a map lookup per block.
            let Some(cells) = self.buffer.section(pack_pos(scx, scy, scz)) else { continue };
            // Every cell inside the bounds is allowed (`All`, `AllInBox`): no box test per block.
            let whole = checker.all_allowed();
            let b = checker.bounds();
            let (bx0, by0, bz0) = (scx * 16, scy * 16, scz * 16);
            // (a checker's bounds lie inside the section; clamped so a cell index never leaves it)
            let (x0, x1) = (b.min_x.max(0), b.max_x.min(15));
            let (y0, y1) = (b.min_y.max(0), b.max_y.min(15));
            let (z0, z1) = (b.min_z.max(0), b.max_z.min(15));
            // The palette entry of the last state seen: runs of one state need no lookup.
            let mut last: Option<(u32, u32)> = None;
            for z in z0..=z1 {
                for x in x0..=x1 {
                    let mut open: Option<ColumnRun> = None;
                    for y in y0..=y1 {
                        let state = cells[((y << 8) | (z << 4) | x) as usize];
                        if state == empty || !(whole || checker.allowed(x, y, z)) {
                            runs.extend(open.take());
                            continue;
                        }
                        blocks += 1;
                        let block = match last {
                            Some((seen, block)) if seen == state => block,
                            _ => {
                                let block = *index.entry(state).or_insert_with(|| {
                                    palette.push(state);
                                    (palette.len() - 1) as u32
                                });
                                last = Some((state, block));
                                block
                            }
                        };
                        match open.as_mut() {
                            Some(run) if run.block == block => run.height += 1,
                            _ => {
                                runs.extend(open.take());
                                open = Some(ColumnRun { x: bx0 + x, z: bz0 + z, y: by0 + y, height: 1, block });
                            }
                        }
                    }
                    runs.extend(open);
                }
            }

            if !self.allow_nbt {
                continue;
            }
            let key = pack_pos(scx, scy, scz);
            if let Some(map) = self.buffer.block_entities(key) {
                for &offset in map.keys() {
                    let o = offset as u16 as i32;
                    let (x, y, z) = (o & 15, (o >> 4) & 15, (o >> 8) & 15);
                    let inside = (b.min_x..=b.max_x).contains(&x)
                        && (b.min_y..=b.max_y).contains(&y)
                        && (b.min_z..=b.max_z).contains(&z);
                    if !inside || !checker.allowed(x, y, z) {
                        continue;
                    }
                    let pos: BlockPos = (bx0 + x, by0 + y, bz0 + z);
                    if let Some(state) = self.buffer.get(pos.0, pos.1, pos.2) {
                        with_data.push((pos, key, offset, state));
                    }
                }
            }
        }

        if runs.is_empty() {
            return Some(blocks);
        }
        match host.write_runs(dim, &palette, &runs) {
            Some(changed) => self.stats.blocks_changed += changed,
            None => {
                self.stats.bulk_refused += 1;
                return None;
            }
        }

        // Block entity data of this chunk, loaded in one bulk edit after its blocks are written.
        let mut entities: Vec<(BlockPos, Vec<u8>)> = Vec::new();
        for (pos, key, offset, state) in with_data {
            if !host.has_block_entity(state) || !host.sync_block_entity(dim, pos, state) {
                continue;
            }
            if host.is_game_master_block(dim, pos) && !host.can_use_game_master_blocks(self.executor) {
                self.game_master_warning = true;
                continue;
            }
            let Some(entity) = self.buffer.block_entities(key).and_then(|map| map.get(&offset)) else { continue };
            match block_entity_bytes(entity) {
                Ok(nbt) => entities.push((pos, nbt)),
                Err(e) => host.log_info(&format!("WARN: skipped block entity at {},{},{}: {e:?}", pos.0, pos.1, pos.2)),
            }
        }
        if !entities.is_empty() {
            host.load_block_entities(dim, &entities);
        }
        Some(blocks)
    }

    /// Write every block of one chunk (Java: the body of the `chunkFutures` loop). Returns the blocks visited.
    fn write_chunk_block_by_block(
        &mut self,
        host: &mut dyn SetBlockHost,
        dim: &str,
        cx: i32,
        cz: i32,
        sections: Vec<(i32, i32, i32)>,
    ) -> usize {
        let mut visited = 0usize;
        let (min_section, max_section) = host.section_y_range(dim);
        let mut chunk_changed = false;
        let mut light_changed = false;
        // Block entity data of this chunk, loaded in one bulk edit after its blocks are written.
        let mut entities: Vec<(BlockPos, Vec<u8>)> = Vec::new();

        for (scx, scy, scz) in sections {
            if scy < min_section || scy > max_section {
                continue;
            }
            let checker = integration::check_section(&mut *host, self.executor, dim, scx, scy, scz);
            if checker.none_allowed() {
                self.stats.denied_sections += 1;
                continue;
            }
            let bounds = checker.bounds();

            let had_only_air = host.section_has_only_air(dim, scx, scy, scz);
            let (bx0, by0, bz0) = (scx * 16, scy * 16, scz * 16);

            for y in bounds.min_y..=bounds.max_y {
                for z in bounds.min_z..=bounds.max_z {
                    for x in bounds.min_x..=bounds.max_x {
                        let pos: BlockPos = (bx0 + x, by0 + y, bz0 + z);
                        // `get` returns None for the buffer's empty state, which is skipped.
                        let Some(state) = self.buffer.get(pos.0, pos.1, pos.2) else { continue };
                        visited += 1;
                        if had_only_air && host.is_air(state) {
                            continue;
                        }
                        if !checker.allowed(x, y, z) {
                            continue;
                        }

                        let old = host.set_block_raw(dim, pos, state);
                        if old != state {
                            chunk_changed = true;
                            host.update_heightmaps(dim, pos, state);
                            light_changed |= host.light_properties_differ(old, state);
                            if host.block_entity_must_be_removed(old, state) {
                                host.remove_block_entity(dim, pos);
                            }
                            host.update_poi(dim, pos, old, state);
                        }

                        if host.has_block_entity(state) {
                            let present = host.sync_block_entity(dim, pos, state);
                            if present && self.allow_nbt {
                                if host.is_game_master_block(dim, pos) && !host.can_use_game_master_blocks(self.executor) {
                                    self.game_master_warning = true;
                                } else {
                                    let offset = (x | (y << 4) | (z << 8)) as i16;
                                    let entity = self
                                        .buffer
                                        .block_entities(pack_pos(scx, scy, scz))
                                        .and_then(|map| map.get(&offset));
                                    if let Some(entity) = entity {
                                        match block_entity_bytes(entity) {
                                            Ok(nbt) => entities.push((pos, nbt)),
                                            Err(e) => host.log_info(&format!(
                                                "WARN: skipped block entity at {},{},{}: {e:?}",
                                                pos.0, pos.1, pos.2
                                            )),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let now_only_air = host.section_has_only_air(dim, scx, scy, scz);
            if had_only_air != now_only_air {
                host.update_section_emptiness(dim, scx, scy, scz, now_only_air);
            }
        }

        if !entities.is_empty() {
            host.load_block_entities(dim, &entities);
            chunk_changed = true;
        }
        if chunk_changed {
            host.send_chunk(dim, cx, cz);
            host.mark_chunk_unsaved(dim, cx, cz);
        }
        if light_changed {
            host.light_chunk(dim, cx, cz);
        }
        visited
    }
}

impl PendingOperation for SetBlockBufferOperation {
    fn is_finished(&self) -> bool {
        self.finished
    }

    fn executor(&self) -> u128 {
        self.executor
    }

    fn tick(&mut self, host: &mut dyn SetBlockHost, dim: &str) -> Result<(), SetBlockError> {
        let mut budget = TickBudget::for_host(&*host);
        self.tick_within(host, dim, &mut budget)
    }

    fn tick_within(&mut self, host: &mut dyn SetBlockHost, dim: &str, budget: &mut TickBudget) -> Result<(), SetBlockError> {
        if !self.pending.is_empty() {
            self.start_futures(host, dim);
        }

        // Process in order. A chunk that is still loading stops this tick (Java `return`). Past the tick's budget
        // (blocks and time, shared by the dimension's buffers) the rest waits for the next tick, so a big paste does
        // not stop the server (Java writes it all at once).
        while let Some((cx, cz, fut, _)) = self.futures.front() {
            let (cx, cz, fut) = (*cx, *cz, *fut);
            if !budget.may_write() {
                return Ok(());
            }
            if fut == Fut::Loading {
                match host.chunk_load_state(dim, cx, cz) {
                    ChunkLoadState::Pending => {
                        self.head_wait += 1;
                        if self.head_wait <= CHUNK_LOAD_TIMEOUT_TICKS {
                            return Ok(());
                        }
                        host.log_info(&format!(
                            "WARN: Axiom buffer of {}: chunk {cx},{cz} did not load in {CHUNK_LOAD_TIMEOUT_TICKS} ticks, its blocks are left out",
                            uuid_string(self.executor)
                        ));
                        self.futures.pop_front();
                        host.release_chunk_load(dim, cx, cz);
                        self.head_wait = 0;
                        continue;
                    }
                    ChunkLoadState::Failed => {
                        self.release_loading(host, dim);
                        return Err(SetBlockError::ChunkLoadFailed { x: cx, z: cz });
                    }
                    ChunkLoadState::Loaded => {}
                }
            }
            let Some((_, _, _, sections)) = self.futures.pop_front() else { break };
            self.head_wait = 0;

            // A chunk that unloaded while queued is skipped. Java would hold the chunk object.
            if host.is_chunk_loaded(dim, cx, cz) {
                let visited = self.write_chunk(host, dim, cx, cz, sections);
                budget.spend(visited);
            } else {
                self.stats.chunks_skipped_unloaded += 1;
            }
            if fut == Fut::Loading {
                host.release_chunk_load(dim, cx, cz);
            }
        }

        if !self.pending.is_empty() {
            return Ok(());
        }

        if self.game_master_warning {
            host.send_system_message(
                self.executor,
                "Unable to set data for Game Master block since you don't have op",
                true,
            );
        }
        let st = &self.stats;
        host.log_info(&format!(
            "block buffer of {} done: {} sections, {} refused by region checks, {} chunks written ({} left out unloaded), {} blocks visited, {} changed, bulk edit refused {} times",
            uuid_string(self.executor),
            st.sections,
            st.denied_sections,
            st.chunks_written,
            st.chunks_skipped_unloaded,
            st.blocks_visited,
            st.blocks_changed,
            st.bulk_refused
        ));
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::horizon_axiom_core::setblock::permission::SectionPermissionChecker;
    use crate::horizon_axiom_core::setblock::test_support::{Call, FakeHost};

    /// Same empty state and palette bits as `FakeHost`.
    const EMPTY: u32 = 0;

    fn buffer_with(state: u32) -> BlockBuffer {
        let mut b = BlockBuffer::new(EMPTY, 15);
        b.set(1, 2, 3, state);
        b
    }

    #[test]
    fn block_buffer_op_writes_the_section_when_chunk_is_loaded() {
        let mut host = FakeHost::new("minecraft:overworld");
        let mut op = SetBlockBufferOperation::new(1, buffer_with(5), false);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("minecraft:overworld", (1, 2, 3)), 5);
        assert!(host.calls.contains(&Call::SendChunk(0, 0)));
    }

    #[test]
    fn block_buffer_op_waits_while_a_chunk_loads() {
        let mut host = FakeHost::new("minecraft:overworld");
        host.chunk_states.insert(("minecraft:overworld".into(), 0, 0), ChunkLoadState::Pending);
        let mut op = SetBlockBufferOperation::new(1, buffer_with(5), false);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(!op.is_finished());
        assert_eq!(host.block_state("minecraft:overworld", (1, 2, 3)), 0);
        assert!(host.calls.contains(&Call::RequestLoad(0, 0)));

        host.chunk_states.insert(("minecraft:overworld".into(), 0, 0), ChunkLoadState::Loaded);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("minecraft:overworld", (1, 2, 3)), 5);
    }

    #[test]
    fn block_buffer_op_fails_when_a_chunk_fails_to_load() {
        let mut host = FakeHost::new("minecraft:overworld");
        host.chunk_states.insert(("minecraft:overworld".into(), 0, 0), ChunkLoadState::Failed);
        let mut op = SetBlockBufferOperation::new(1, buffer_with(5), false);
        assert!(matches!(op.tick(&mut host, "minecraft:overworld"), Err(SetBlockError::ChunkLoadFailed { x: 0, z: 0 })));
    }

    #[test]
    fn section_denied_by_region_is_skipped() {
        let mut host = FakeHost::new("minecraft:overworld");
        host.region = SectionPermissionChecker::None;
        let mut op = SetBlockBufferOperation::new(1, buffer_with(5), false);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("minecraft:overworld", (1, 2, 3)), 0);
    }

    /// A buffer: `state` in every listed (chunk x, chunk z) for blocks x 0..16, z 0..16, y 0..`height`.
    fn columns(chunks: &[(i32, i32)], height: i32, state: u32) -> BlockBuffer {
        let mut b = BlockBuffer::new(EMPTY, 15);
        for &(cx, cz) in chunks {
            for x in 0..16 {
                for z in 0..16 {
                    for y in 0..height {
                        b.set(cx * 16 + x, y, cz * 16 + z, state);
                    }
                }
            }
        }
        b
    }

    #[test]
    fn bulk_host_gets_the_chunk_as_column_runs() {
        let mut host = FakeHost::new("minecraft:overworld");
        host.bulk = true;
        let mut op = SetBlockBufferOperation::new(1, columns(&[(0, 0)], 16, 5), false);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(op.is_finished());
        // one run of 16 per column, nothing block by block
        assert!(host.calls.contains(&Call::Runs(256)));
        assert!(!host.calls.iter().any(|c| matches!(c, Call::RawSet(..))));
        assert_eq!(host.block_state("minecraft:overworld", (15, 15, 15)), 5);
        assert_eq!(host.block_state("minecraft:overworld", (0, 16, 0)), 0);
    }

    #[test]
    fn bulk_and_block_by_block_write_the_same_blocks() {
        let buffer = || {
            let mut b = BlockBuffer::new(EMPTY, 15);
            for i in 0..4096 {
                let (x, y, z) = (i % 16, (i / 16) % 16, i / 256);
                // stripes, gaps (the empty state is left out) and a second section above
                let state = [3, 3, 7, 0, 9][(x + 2 * y + 3 * z) as usize % 5];
                b.set(x, y, z, state);
                b.set(x, y + 16, z, if (x + z) % 2 == 0 { 4 } else { 0 });
            }
            b
        };
        let run = |bulk: bool| {
            let mut host = FakeHost::new("d");
            host.bulk = bulk;
            host.set("d", (1, 3, 0), 2); // an existing block where the buffer has a gap stays
            let mut op = SetBlockBufferOperation::new(1, buffer(), false);
            op.tick(&mut host, "d").unwrap();
            assert!(op.is_finished());
            let mut blocks: Vec<_> = host.blocks.into_iter().filter(|(_, s)| *s != 0).collect();
            blocks.sort();
            blocks
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn region_limits_hold_on_the_bulk_path() {
        let mut host = FakeHost::new("minecraft:overworld");
        host.bulk = true;
        host.region = SectionPermissionChecker::None;
        let mut op = SetBlockBufferOperation::new(1, columns(&[(0, 0)], 16, 5), false);
        op.tick(&mut host, "minecraft:overworld").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("minecraft:overworld", (1, 2, 3)), 0);
        assert!(!host.calls.iter().any(|c| matches!(c, Call::Runs(_))));
    }

    #[test]
    fn a_big_buffer_is_spread_over_ticks() {
        let mut host = FakeHost::new("d");
        host.bulk = true;
        host.blocks_per_tick = 4096; // one section a tick
        let mut op = SetBlockBufferOperation::new(1, columns(&[(0, 0), (1, 0), (2, 0)], 16, 5), false);
        op.tick(&mut host, "d").unwrap();
        assert!(!op.is_finished());
        assert_eq!(host.block_state("d", (0, 0, 0)), 5);
        assert_eq!(host.block_state("d", (32, 0, 0)), 0);
        op.tick(&mut host, "d").unwrap();
        assert!(!op.is_finished());
        op.tick(&mut host, "d").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("d", (47, 15, 15)), 5);
    }

    /// Tick guard: the buffers of one tick share the tick's budget. Before, every buffer had a budget of its own,
    /// so any number of buffers arriving in one tick were all written in it.
    #[test]
    fn buffers_of_one_tick_share_its_budget() {
        let mut host = FakeHost::new("d");
        host.bulk = true;
        host.blocks_per_tick = 4096; // one section a tick
        let mut q = OperationQueue::new();
        q.add(&mut host, "d", Box::new(SetBlockBufferOperation::new(1, columns(&[(0, 0)], 16, 5), false))).unwrap();
        q.add(&mut host, "d", Box::new(SetBlockBufferOperation::new(1, columns(&[(1, 0)], 16, 6), false))).unwrap();
        assert_eq!(host.block_state("d", (0, 0, 0)), 5);
        assert_eq!(host.block_state("d", (16, 0, 0)), 0, "the second buffer waits for the next tick");
        q.tick_dim(&mut host, "d"); // the end of this tick: its budget is spent
        assert_eq!(host.block_state("d", (16, 0, 0)), 0);
        q.tick_dim(&mut host, "d");
        assert_eq!(host.block_state("d", (16, 15, 15)), 6);
        assert!(q.is_empty());
    }

    /// Tick guard: past the time limit a tick writes no further chunk (the first chunk of a tick always goes).
    #[test]
    fn the_time_limit_ends_the_tick_after_a_chunk() {
        let mut host = FakeHost::new("d");
        host.bulk = true;
        host.blocks_per_tick = usize::MAX;
        host.tick_time = Some(std::time::Duration::ZERO);
        let mut op = SetBlockBufferOperation::new(1, columns(&[(0, 0), (1, 0), (2, 0)], 1, 5), false);
        op.tick(&mut host, "d").unwrap();
        assert!(!op.is_finished());
        assert_eq!(host.block_state("d", (0, 0, 0)), 5);
        assert_eq!(host.block_state("d", (16, 0, 0)), 0);
        op.tick(&mut host, "d").unwrap();
        op.tick(&mut host, "d").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("d", (32, 0, 0)), 5);
    }

    /// The bulk path reads the buffer's sections directly; a region checker with partial boxes still decides every
    /// block as on the block-by-block path.
    #[test]
    fn bulk_and_block_by_block_agree_under_partial_region_boxes() {
        use crate::horizon_axiom_core::setblock::permission::LocalBox;
        let run = |bulk: bool| {
            let mut host = FakeHost::new("d");
            host.bulk = bulk;
            host.region = SectionPermissionChecker::from_allowed_boxes(vec![
                LocalBox::new(0, 0, 0, 7, 7, 7),
                LocalBox::new(8, 8, 8, 15, 15, 15),
            ]);
            let mut b = BlockBuffer::new(EMPTY, 15);
            for i in 0..4096 {
                let (x, y, z) = (i % 16, (i / 16) % 16, i / 256);
                b.set(x, y, z, [3, 3, 7, 0, 9][(x + 2 * y + 3 * z) as usize % 5]);
            }
            let mut op = SetBlockBufferOperation::new(1, b, false);
            op.tick(&mut host, "d").unwrap();
            assert!(op.is_finished());
            let mut blocks: Vec<_> = host.blocks.into_iter().filter(|(_, s)| *s != 0).collect();
            blocks.sort();
            blocks
        };
        let bulk = run(true);
        assert!(!bulk.is_empty());
        assert!(bulk.iter().all(|((_, (x, y, z)), _)| (x < &8 && y < &8 && z < &8) || (x > &7 && y > &7 && z > &7)));
        assert_eq!(bulk, run(false));
    }

    /// Bug: a chunk whose load never finished held the operation, and every later buffer of the dimension
    /// behind it, for good.
    #[test]
    fn a_chunk_that_never_loads_is_left_out_after_the_timeout() {
        let mut host = FakeHost::new("d");
        host.bulk = true;
        host.chunk_states.insert(("d".into(), 0, 0), ChunkLoadState::Pending);
        let mut op = SetBlockBufferOperation::new(1, columns(&[(0, 0), (1, 0)], 1, 5), false);
        for _ in 0..CHUNK_LOAD_TIMEOUT_TICKS {
            op.tick(&mut host, "d").unwrap();
        }
        assert!(!op.is_finished());
        op.tick(&mut host, "d").unwrap();
        assert!(op.is_finished());
        assert_eq!(host.block_state("d", (0, 0, 0)), 0);
        assert_eq!(host.block_state("d", (16, 0, 0)), 5);
    }

    #[test]
    fn chunk_key_matches_java_chunkpos_as_long() {
        // Java ChunkPos.asLong puts x in the low word and z in the high word.
        assert_eq!(chunk_key(1, 0), 1);
        assert_eq!(chunk_key(0, 1), 1i64 << 32);
        assert_eq!(chunk_key(-1, 0), 0xFFFF_FFFF);
    }

    #[test]
    fn denied_region_checker_type_is_reachable() {
        let c = SectionPermissionChecker::None;
        assert!(c.none_allowed());
    }
}
