use crate::{
    Scene,
    camera::View,
    package::{GamePackage, TileArchive},
    texture::{DecodedTexture, MAX_TEXTURE_PIXELS, MAX_TEXTURES, TextureAsset},
    tilemap::{
        Cell, Layer, LayerInfo,
        chunks::{ChunkId, SIDE},
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex},
};
use uuid::Uuid;

// Keep recently used tile pixels off the GPU so a camera reversal can reuse them.
const CACHE_BYTES: usize = 8 * 1024 * 1024;

type Sources = BTreeMap<Uuid, Source>;
struct Source {
    png: Png,
    asset: TextureAsset,
}

enum Png {
    Encoded(Result<Vec<u8>, String>),
    Archived(TileArchive, Uuid),
}

/// Counters describing how streamed tile textures were prepared for rendering.
#[derive(Clone, Copy, Debug, Default)]
pub struct TileStreamMetrics {
    /// Frames whose required streamed textures were prepared.
    pub prepared_frames: u64,
    /// Times a pending or running background prefetch was replaced before finishing.
    pub cancelled_prefetches: u64,
    /// Largest number of streamed texture pixels resident on the GPU at once, counted while staging before the previous frame's textures are released.
    pub peak_gpu_pixels: u64,
    /// Streamed texture pixels the last prepared frame requires.
    pub gpu_pixels: u64,
}

pub(super) struct TileStream {
    sources: Arc<Sources>,
    indices: Vec<(Uuid, TileIndex)>,
    spare: FramePlan,
    cache: DecodedCache,
    png_bytes: Vec<u8>,
    planes: Option<PlaneSlots>,
    resident_pngs: bool,
    pub(super) upload_batch: usize,
    prefetch: Option<Prefetch>,
    pub(super) metrics: TileStreamMetrics,
}

// V2 archives and inline tiles within the decoded cache budget reserve
// immutable-size GPU slots. A loaded tile never needs a second upload.
struct PlaneSlots {
    loaded: BTreeMap<Uuid, bool>,
    inline_outlines: BTreeMap<Uuid, Vec<[f32; 2]>>,
    scratch: Vec<u8>,
}

impl TileStream {
    pub(super) fn new(game: &GamePackage, tiles: BTreeSet<Uuid>) -> Result<Self, String> {
        let sources: Sources = tiles
            .into_iter()
            .map(|id| {
                let asset = game
                    .project
                    .textures
                    .get(&id)
                    .ok_or("Missing tile texture metadata")?;
                let png = if let Some(archive) = game.archived_texture(id) {
                    Png::Archived(archive.clone(), id)
                } else {
                    Png::Encoded(GamePackage::decode_texture_bytes(
                        game.textures.get(&id).ok_or("Missing tile texture data")?,
                    ))
                };
                Ok((
                    id,
                    Source {
                        png,
                        asset: asset.clone(),
                    },
                ))
            })
            .collect::<Result<_, String>>()?;
        // Inline tiles that fit the existing cache can prepare their pixels
        // before the first frame. Disk archives must retain lazy reads. A bad
        // offscreen tile must never prevent rendering a working camera view.
        let mut cache = DecodedCache {
            textures: VecDeque::with_capacity(sources.len()), bytes: 0,
        };
        let fits = sources.values().try_fold(CACHE_BYTES, |room, source| {
            if !matches!(source.png, Png::Encoded(_)) {
                return None;
            }
            let pixels = (source.asset.width as usize).checked_mul(source.asset.height as usize)?;
            room.checked_sub(pixels.checked_mul(4)?)
        });
        let mut inline_outlines = BTreeMap::new();
        if fits.is_some() {
            for (&id, source) in &sources {
                if let Png::Encoded(Ok(bytes)) = &source.png
                    && let Ok(texture) = source.asset.decode(bytes)
                {
                    let outline = crate::effects::alpha_outline(texture.width, texture.height, &texture.rgba);
                    inline_outlines.insert(id, outline.into_iter().map(|p| p.to_array()).collect());
                    cache.insert(id, Arc::new(texture));
                }
            }
        }
        let archived = sources.iter().all(|(&id, source)| {
            matches!(&source.png, Png::Archived(archive, _) if archive.outline(id).is_some())
        });
        let planes = (!sources.is_empty() && (archived || fits.is_some())).then(|| {
            // Corrupt inline tiles have no slot. Fail only if a view requires one.
            let loaded: BTreeMap<_, _> = sources.keys()
                .filter(|id| archived || inline_outlines.contains_key(*id))
                .map(|&id| (id, false)).collect();
            let largest = loaded.keys().map(|id| {
                let asset = &sources[id].asset;
                asset.width as usize * asset.height as usize * 4
            }).max().unwrap_or(0);
            PlaneSlots { loaded, inline_outlines, scratch: vec![0; largest] }
        });
        let sources = Arc::new(sources);
        let prefetch = (planes.is_none() && !sources.is_empty())
            .then(|| Prefetch::start(sources.clone()))
            .flatten();
        Ok(Self {
            png_bytes: if planes.is_some() { Vec::new() } else { png_buffer(&sources) },
            planes,
            resident_pngs: false,
            upload_batch: usize::MAX,
            cache,
            sources,
            indices: game
                .project
                .scenes()
                .map(|scene| {
                    let mut index = TileIndex::default();
                    index.update(scene);
                    (scene.id, index)
                })
                .collect(),
            spare: FramePlan::with_capacity(game),
            prefetch,
            metrics: Default::default(),
        })
    }

    pub(super) fn plane_slots(&self) -> impl Iterator<Item = (Uuid, [u32; 2], &[[f32; 2]])> {
        self.planes.iter().flat_map(move |slots| slots.loaded.keys().map(move |&id| {
            let source = &self.sources[&id];
            let outline = match &source.png {
                Png::Archived(archive, _) => archive.outline(id).unwrap(),
                Png::Encoded(_) => slots.inline_outlines[&id].as_slice(),
            };
            (id, [source.asset.width, source.asset.height], outline)
        }))
    }

    pub(super) fn validate_plane_budget(
        &self,
        resident_count: usize,
        resident_pixels: u64,
        max_dimension: u32,
        resident: impl Fn(Uuid) -> bool,
    ) -> Result<(), String> {
        let mut count = resident_count;
        let mut pixels = resident_pixels;
        for (id, [width, height], _) in self.plane_slots() {
            if width == 0 || height == 0 || width.max(height) > max_dimension {
                return Err(format!(
                    "Tile slot {id} dimensions {width}x{height} are outside the GPU limit 1..={max_dimension}"
                ));
            }
            if !resident(id) {
                count = count.saturating_add(1);
                pixels = pixels.saturating_add(u64::from(width) * u64::from(height));
            }
        }
        if count > MAX_TEXTURES || pixels > MAX_TEXTURE_PIXELS {
            return Err("GPU texture budget exceeded while reserving tile slots".into());
        }
        Ok(())
    }

    #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
    pub(super) fn has_unloaded_plane(&self, required: &[Uuid]) -> bool {
        self.planes
            .as_ref()
            .is_some_and(|slots| required.iter().any(|id| slots.loaded.get(id) == Some(&false)))
    }

    pub(super) fn zero_plane(&self, len: usize) -> &[u8] {
        &self.planes.as_ref().expect("prepared tile slots").scratch[..len]
    }

    pub(super) fn uses_planes(&self) -> bool {
        self.planes.is_some()
    }

    pub(super) fn fill_planes(
        &mut self, required: &[Uuid], mut upload: impl FnMut(Uuid, &[u8]) -> Result<(), &'static str>,
    ) -> Result<(), (Uuid, &'static str)> {
        let slots = self.planes.as_mut().expect("prepared tile slots");
        for id in required {
            let loaded = slots.loaded.get_mut(id).ok_or((*id, "Unreserved tile slot"))?;
            if *loaded { continue; }
            let source = &self.sources[id];
            let result = match &source.png {
                Png::Archived(archive, _) => {
                    let len = source.asset.width as usize * source.asset.height as usize * 4;
                    let rgba = &mut slots.scratch[..len];
                    archive.read_plane(*id, rgba).map_err(|error| (*id, error))?;
                    upload(*id, rgba)
                }
                Png::Encoded(_) => {
                    let image = self.cache.get(*id).expect("prepared inline tile");
                    upload(*id, &image.rgba)
                }
            };
            result.map_err(|error| (*id, error))?;
            *loaded = true;
        }
        Ok(())
    }

    // V1 archives have no raw planes and large inline PNGs cannot stay in
    // the decoded cache. Only deployment pins these images. Other consumers
    // can still use the bounded LRU and speculative reads.
    pub(super) fn prepare_pngs(
        &mut self, mut install: impl FnMut(Uuid, &DecodedTexture) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.sources.is_empty() || self.uses_planes() || self.resident_pngs {
            return Ok(());
        }
        self.shutdown_prefetch()?;
        self.cache = DecodedCache::default();
        for (&id, source) in self.sources.iter() {
            // A corrupt offscreen tile must not prevent starting the game.
            // Only successfully verified images get a GPU slot.
            if let Ok(image) = decode(source, &mut self.png_bytes) {
                install(id, &image)?;
            }
        }
        self.png_bytes = Vec::new();
        self.resident_pngs = true;
        Ok(())
    }

    pub(super) fn resident_pngs(&self) -> bool {
        self.resident_pngs
    }

    pub(super) fn cancel_plan(&mut self, plan: FramePlan) {
        self.spare = plan;
    }

    pub(super) fn has_streamed_images(&self) -> bool {
        !self.sources.is_empty()
    }

    pub(super) fn shutdown_prefetch(&mut self) -> Result<bool, &'static str> {
        match self.prefetch.take() {
            Some(mut worker) => worker.shutdown(),
            None => Ok(false),
        }
    }

    pub(super) fn recycle_plan(&mut self, mut plan: FramePlan) -> Vec<bool> {
        let visible = std::mem::take(&mut plan.visible);
        self.spare = plan;
        visible
    }

    pub(super) fn recycle_visibility(&mut self, visible: Vec<bool>) {
        self.spare.visible = visible;
    }

    pub(super) fn manages(&self, id: Uuid) -> bool {
        self.sources.contains_key(&id)
    }

    pub(super) fn plan(&mut self, scene: &Scene, view: &View, aspect: f32) -> FramePlan {
        let index = match self.indices.iter().position(|(id, _)| *id == scene.id) {
            Some(index) => index,
            None => {
                self.indices.push((scene.id, TileIndex::default()));
                self.indices.len() - 1
            }
        };
        let mut plan = std::mem::take(&mut self.spare);
        let index = &mut self.indices[index].1;
        index.update(scene);
        index.plan(scene, view, aspect, &mut plan);
        plan.required.retain(|id| self.manages(*id));
        plan.required
            .extend(scene.entities.iter().filter_map(|entity| {
                entity
                    .visual
                    .as_ref()?
                    .texture
                    .filter(|id| self.manages(*id))
            }));
        plan.required.sort_unstable();
        plan.required.dedup();
        plan.prefetch.sort_unstable();
        plan.prefetch.dedup();
        plan.prefetch
            .retain(|id| self.manages(*id) && plan.required.binary_search(id).is_err());
        plan
    }

    pub(super) fn decode(&mut self, id: Uuid) -> Result<Arc<DecodedTexture>, String> {
        if let Some(decoded) = self.cache.get(id) {
            return Ok(decoded);
        }
        let decoded = match self.prefetch.as_ref().and_then(|worker| worker.take(id)) {
            Some(decoded) => decoded,
            None => decode(&self.sources[&id], &mut self.png_bytes)?,
        };
        let decoded = Arc::new(decoded);
        self.cache.insert(id, decoded.clone());
        Ok(decoded)
    }

    pub(super) fn publish(&mut self, plan: &FramePlan, pixels: u64, staged_pixels: u64) {
        self.metrics.prepared_frames += 1;
        self.metrics.gpu_pixels = pixels;
        self.metrics.peak_gpu_pixels = self.metrics.peak_gpu_pixels.max(staged_pixels);
        if let Some(worker) = &mut self.prefetch {
            // At most 4 MiB of decoded speculative pixels. Visible textures use the normal GPU budget.
            let mut remaining = 1024 * 1024;
            let mut wanted = std::mem::take(&mut worker.spare);
            wanted.clear();
            wanted.extend(
                plan.prefetch
                    .iter()
                    .copied()
                    .filter(|id| !self.cache.contains(*id))
                    .filter(|id| {
                        let asset = &self.sources[id].asset;
                        let pixels = u64::from(asset.width) * u64::from(asset.height);
                        if pixels > remaining {
                            return false;
                        }
                        remaining -= pixels;
                        true
                    }),
            );
            if worker.replace(wanted) {
                self.metrics.cancelled_prefetches += 1;
            }
        }
    }
}

#[derive(Default)]
struct DecodedCache {
    textures: VecDeque<(Uuid, Arc<DecodedTexture>)>,
    bytes: usize,
}

impl DecodedCache {
    fn contains(&self, id: Uuid) -> bool {
        self.textures.iter().any(|(key, _)| *key == id)
    }

    fn get(&mut self, id: Uuid) -> Option<Arc<DecodedTexture>> {
        let index = self.textures.iter().position(|(key, _)| *key == id)?;
        let tile = self.textures.remove(index)?;
        let decoded = tile.1.clone();
        self.textures.push_back(tile);
        Some(decoded)
    }

    fn insert(&mut self, id: Uuid, decoded: Arc<DecodedTexture>) {
        let bytes = decoded.rgba.len();
        if bytes > CACHE_BYTES {
            return;
        }
        while self.bytes > CACHE_BYTES - bytes {
            let (_, evicted) = self
                .textures
                .pop_front()
                .expect("cache contains counted bytes");
            self.bytes -= evicted.rgba.len();
        }
        self.bytes += bytes;
        self.textures.push_back((id, decoded));
    }
}

fn png_buffer(sources: &Sources) -> Vec<u8> {
    let largest = sources.values().filter_map(|source| match &source.png {
        Png::Archived(archive, id) => Some(archive.encoded_len(*id)),
        Png::Encoded(_) => None,
    }).max().unwrap_or(0);
    Vec::with_capacity(largest)
}

fn decode(source: &Source, scratch: &mut Vec<u8>) -> Result<DecodedTexture, String> {
    let bytes = match &source.png {
        Png::Encoded(png) => png.as_deref().map_err(Clone::clone)?,
        Png::Archived(archive, id) => {
            archive.read_into(*id, scratch)?;
            scratch.as_slice()
        }
    };
    source.asset.decode(bytes)
}

#[derive(Default)]
pub(super) struct FramePlan {
    pub(super) visible: Vec<bool>,
    pub(super) required: Vec<Uuid>,
    prefetch: Vec<Uuid>,
}

impl FramePlan {
    fn with_capacity(game: &GamePackage) -> Self {
        let tiles = game
            .project
            .scenes()
            .map(|s| s.tiles.len())
            .max()
            .unwrap_or(0);
        let required = game
            .project
            .scenes()
            .map(|s| s.tiles.len() + s.entities.len())
            .max()
            .unwrap_or(0);
        Self {
            visible: Vec::with_capacity(tiles),
            required: Vec::with_capacity(required),
            prefetch: Vec::with_capacity(tiles),
        }
    }
}

#[derive(Default)]
struct TileIndex {
    layout: Vec<(Layer, Cell)>,
    chunks: BTreeMap<ChunkId, Vec<usize>>,
}

impl TileIndex {
    fn update(&mut self, scene: &Scene) {
        let layout = scene.tiles.iter().map(|tile| (tile.layer, tile.cell));
        if self.layout.iter().copied().eq(layout.clone()) {
            return;
        }
        self.layout.clear();
        self.layout.extend(layout);
        self.chunks.clear();
        for (index, &(layer, cell)) in self.layout.iter().enumerate() {
            self.chunks
                .entry(ChunkId::for_cell(layer, cell))
                .or_default()
                .push(index);
        }
    }

    fn plan(&self, scene: &Scene, view: &View, aspect: f32, plan: &mut FramePlan) {
        plan.visible.clear();
        plan.visible.resize(self.layout.len(), false);
        plan.required.clear();
        plan.prefetch.clear();
        let planar = view.mode == "2d"
            && view.center.iter().all(|value| value.is_finite())
            && view.zoom.is_finite();
        let half = view.enclosing_half_extent(aspect);
        for (id, indices) in &self.chunks {
            let Some(layer) = scene
                .layers
                .iter()
                .rfind(|layer| layer.visible && layer.id == id.layer
                    && (view.mode != "2d" || view.framing.shows_layer(Some(layer.id))))
            else {
                continue;
            };
            if !planar || overlaps(layer, id.coordinate, view.center, half, 0.) {
                for &index in indices {
                    plan.visible[index] = true;
                    plan.required.extend(scene.tiles[index].texture);
                }
            } else if overlaps(layer, id.coordinate, view.center, half, f32::from(SIDE)) {
                plan.prefetch.extend(
                    indices
                        .iter()
                        .filter_map(|&index| scene.tiles[index].texture),
                );
            }
        }
    }
}

fn overlaps(layer: &LayerInfo, chunk: Cell, center: [f32; 3], half: [f32; 2], cells: f32) -> bool {
    let [x, y] = chunk.map(|value| value * SIDE);
    let lower = layer.corners_for_view([x, y], 0, true)[0];
    let upper = layer.corners_for_view([x + (SIDE - 1), y + (SIDE - 1)], 0, true)[2];
    let pitch = layer.grid.map_or([1.; 2], |grid| grid.pitch);
    (0..2).all(|axis| {
        let radius = half[axis] + cells * pitch[axis] + 0.0001;
        lower[axis] <= center[axis] + radius && upper[axis] >= center[axis] - radius
    })
}

#[derive(Default)]
struct Queue {
    generation: u64,
    closed: bool,
    busy: bool,
    pending: Vec<Uuid>,
    ready: BTreeMap<Uuid, DecodedTexture>,
}

impl Queue {
    fn put(&mut self, generation: u64, id: Uuid, texture: DecodedTexture) {
        if self.generation == generation && !self.closed {
            self.ready.insert(id, texture);
        }
    }
}

struct Prefetch {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
    wanted: Vec<Uuid>,
    spare: Vec<Uuid>,
}

impl Prefetch {
    fn start(sources: Arc<Sources>) -> Option<Self> {
        let mut scratch = png_buffer(&sources);
        let mut wanted = Vec::with_capacity(sources.len());
        let queue = Arc::new((Mutex::new(Queue {
            pending: Vec::with_capacity(sources.len()), ..Queue::default()
        }), Condvar::new()));
        let shared = queue.clone();
        let capacity = sources.len();
        let thread = std::thread::Builder::new()
            .name("mir-tile-png".into())
            .spawn(move || {
                let (lock, wake) = &*shared;
                loop {
                    let mut state = wake
                        .wait_while(lock.lock().unwrap(), |state| {
                            !state.closed && state.pending.is_empty()
                        })
                        .unwrap();
                    if state.closed {
                        return;
                    }
                    std::mem::swap(&mut wanted, &mut state.pending);
                    let generation = state.generation;
                    state.busy = true;
                    drop(state);
                    for id in wanted.drain(..) {
                        {
                            let state = lock.lock().unwrap();
                            if state.closed || state.generation != generation {
                                break;
                            }
                        }
                        if let Ok(texture) = decode(&sources[&id], &mut scratch) {
                            lock.lock().unwrap().put(generation, id, texture);
                        }
                    }
                    lock.lock().unwrap().busy = false;
                }
            })
            .ok()?;
        Some(Self {
            queue,
            thread: Some(thread),
            wanted: Vec::with_capacity(capacity),
            spare: Vec::with_capacity(capacity),
        })
    }

    fn close(&self) {
        // Release the queue lock before joining. An in-flight decoder needs it
        // to discard its result, clear busy and observe the close request.
        self.queue.0.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.queue.1.notify_one();
    }

    fn shutdown(&mut self) -> Result<bool, &'static str> {
        let Some(thread) = self.thread.take() else {
            return Ok(false);
        };
        self.close();
        thread.join().map_err(|_| "Tile PNG prefetch worker panicked")?;
        Ok(true)
    }

    fn take(&self, id: Uuid) -> Option<DecodedTexture> {
        self.queue.0.lock().unwrap().ready.remove(&id)
    }

    fn replace(&mut self, mut wanted: Vec<Uuid>) -> bool {
        if self.wanted == wanted {
            self.spare = wanted;
            return false;
        }
        let mut queue = self.queue.0.lock().unwrap();
        let cancelled = queue.busy || !queue.pending.is_empty();
        queue.generation = queue.generation.wrapping_add(1);
        queue.ready.retain(|id, _| wanted.contains(id));
        let Queue { pending, ready, .. } = &mut *queue;
        pending.clear();
        pending.extend(wanted.iter().copied().filter(|id| !ready.contains_key(id)));
        std::mem::swap(&mut self.wanted, &mut wanted);
        self.spare = wanted;
        self.queue.1.notify_one();
        cancelled
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        // Renderer replacement must release the old sources before returning.
        // shutdown takes the handle once and joins outside the queue lock.
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Project, tilemap::Tile};

    #[test]
    fn plane_budget_enforces_device_dimensions_and_resident_totals() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let mut game = GamePackage::new(Project::new("Tiles".into(), "empty").unwrap());
        let png = crate::texture::test_png();
        let id = Uuid::new_v4();
        let asset = TextureAsset::from_png("tile.png".into(), &png).unwrap();
        game.project.textures.insert(id, asset);
        game.textures.insert(id, STANDARD.encode(png));
        let stream = TileStream::new(&game, BTreeSet::from([id])).unwrap();
        assert_eq!(stream.plane_slots().count(), 1);

        let full_pixels = MAX_TEXTURE_PIXELS;
        let full_count = MAX_TEXTURES;
        let absent = |_| false;
        assert_eq!(
            stream.validate_plane_budget(full_count - 1, full_pixels - 2, 2, absent),
            Ok(())
        );
        assert_eq!(
            stream.validate_plane_budget(full_count, full_pixels, 2, |slot| slot == id),
            Ok(())
        );
        assert!(
            stream
                .validate_plane_budget(full_count - 1, full_pixels - 2, 1, absent)
                .unwrap_err()
                .contains("dimensions 2x1")
        );
        for (count, pixels) in [(full_count, full_pixels - 2), (full_count - 1, full_pixels - 1)] {
            assert_eq!(
                stream.validate_plane_budget(count, pixels, 2, absent),
                Err("GPU texture budget exceeded while reserving tile slots".into())
            );
        }
    }

    #[cfg(feature = "render-allocation-audit")]
    #[test]
    fn prefetch_shutdown_joins_once_and_releases_sources() {
        let sources = Arc::new(Sources::new());
        let mut worker = Prefetch::start(sources.clone()).unwrap();
        assert_eq!(Arc::strong_count(&sources), 2);
        assert_eq!(worker.shutdown(), Ok(true));
        assert_eq!(Arc::strong_count(&sources), 1);
        assert!(worker.queue.0.lock().unwrap().closed);
        assert_eq!(worker.shutdown(), Ok(false));
    }

    #[cfg(feature = "render-allocation-audit")]
    #[test]
    fn inline_tile_errors_are_deferred_and_first_valid_decode_reuses_pixels() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut game = GamePackage::new(Project::new("Tiles".into(), "empty").unwrap());
        let png = crate::texture::test_png();
        let good = Uuid::new_v4();
        let bad = Uuid::new_v4();
        for id in [good, bad] {
            game.project.textures.insert(id, TextureAsset::from_png(format!("{id}.png"), &png).unwrap());
        }
        game.textures.insert(good, STANDARD.encode(&png));
        game.textures.insert(bad, "corrupt".into());
        let mut stream = TileStream::new(&game, BTreeSet::from([good, bad])).unwrap();
        let allocations = allocation_counter::measure(|| {
            let image = stream.decode(good).unwrap();
            assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
        });
        assert_eq!(allocations.count_total, 0);
        assert!(stream.prefetch.is_none());
        let mut uploads = 0;
        let sample = allocation_counter::measure(|| {
            for _ in 0..2 {
                stream.fill_planes(&[good], |id, bytes| {
                    assert_eq!(id, good);
                    assert_eq!(&bytes[..4], &[255, 0, 0, 255]);
                    uploads += 1;
                    Ok(())
                }).unwrap();
                assert_eq!(stream.fill_planes(&[bad], |_, _| unreachable!()),
                    Err((bad, "Unreserved tile slot")));
            }
        });
        assert_eq!(uploads, 1);
        assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
        let last = stream.decode(good).unwrap();
        assert!(stream.decode(bad).is_err());
        assert!(Arc::ptr_eq(&last, &stream.decode(good).unwrap()));
    }

    #[test]
    fn dropping_replaced_prefetch_joins_the_worker() {
        let sources = Arc::new(Sources::new());
        let worker = Prefetch::start(sources.clone()).unwrap();
        drop(worker);
        assert_eq!(Arc::strong_count(&sources), 1);
    }

    #[test]
    fn revisits_negative_and_maximum_grid_chunks_with_the_current_texture() {
        let mut scene = Project::new("World".into(), "empty").unwrap().scene;
        let [left, right, next] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        scene.tiles = vec![
            Tile {
                cell: [-17, 0],
                layer: Layer::Ground,
                texture: Some(left),
                region: None,
            },
            Tile {
                cell: [i16::MAX, 0],
                layer: Layer::Ground,
                texture: Some(right),
                region: None,
            },
        ];
        let mut index = TileIndex::default();
        index.update(&scene);
        let camera = |x| View {
            center: [x, 0., 0.],
            zoom: 2.,
            ..Default::default()
        };
        let mut frame = FramePlan::default();
        index.plan(&scene, &camera(-17.), 1., &mut frame);
        assert_eq!(frame.required, [left]);
        index.plan(&scene, &camera(32767.), 1., &mut frame);
        assert_eq!(frame.required, [right]);
        scene.tiles[0].texture = Some(next);
        index.update(&scene);
        index.plan(&scene, &camera(-17.), 1., &mut frame);
        assert_eq!(frame.visible, [true, false]);
        assert_eq!(frame.required, [next]);
    }

    #[test]
    fn reversing_the_request_retains_wanted_results_and_discards_late_decodes() {
        let mut worker = Prefetch {
            queue: Arc::new((Mutex::new(Queue::default()), Condvar::new())),
            thread: None,
            wanted: Vec::new(),
            spare: Vec::new(),
        };
        let [left, right, shared] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let pixels = || DecodedTexture {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        };
        assert!(!worker.replace(vec![left, shared]));
        let left_generation = worker.queue.0.lock().unwrap().generation;
        worker
            .queue
            .0
            .lock()
            .unwrap()
            .put(left_generation, shared, pixels());
        assert!(worker.replace(vec![right, shared]));
        {
            let mut state = worker.queue.0.lock().unwrap();
            assert_eq!(state.pending, [right]);
            state.put(left_generation, left, pixels());
            let right_generation = state.generation;
            state.put(right_generation, right, pixels());
        }
        assert!(worker.take(left).is_none());
        assert_eq!(worker.take(shared).unwrap().rgba, [1, 2, 3, 255]);
        assert_eq!(worker.take(right).unwrap().rgba, [1, 2, 3, 255]);
    }

    #[test]
    fn decoded_cache_reuses_recent_pixels_and_evicts_by_bytes() {
        let [left, right, next] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let texture = || {
            Arc::new(DecodedTexture {
                width: 1024,
                height: 1024,
                rgba: vec![0; CACHE_BYTES / 2],
            })
        };
        let mut cache = DecodedCache::default();
        let retained = texture();
        cache.insert(left, retained.clone());
        cache.insert(right, texture());
        assert!(Arc::ptr_eq(&cache.get(left).unwrap(), &retained));

        cache.insert(next, texture());
        assert!(!cache.contains(right));
        assert_eq!(cache.bytes, CACHE_BYTES);
        assert!(Arc::ptr_eq(&cache.get(left).unwrap(), &retained));
    }
}
