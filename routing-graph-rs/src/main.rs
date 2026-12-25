use osmpbf::elements::RelMemberType;
use osmpbf::{BlobReader, BlobType, ByteOffset, PrimitiveBlock};
use rayon::prelude::*;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, ErrorKind, Read, SeekFrom, Write};
use std::path::{Path, PathBuf};

type Point = [f64; 2];
type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;

#[derive(Default)]
struct Tags<'a> {
    highway: Option<&'a str>,
    railway: Option<&'a str>,
    foot: Option<&'a str>,
    access: Option<&'a str>,
    foot_conditional: Option<&'a str>,
    access_conditional: Option<&'a str>,
    opening_hours: Option<&'a str>,
    area: Option<&'a str>,
    construction: Option<&'a str>,
    indoor: Option<&'a str>,
    conveying: Option<&'a str>,
    oneway_foot: Option<&'a str>,
    oneway: Option<&'a str>,
    oneway_foot_conditional: Option<&'a str>,
    foot_forward_conditional: Option<&'a str>,
    foot_backward_conditional: Option<&'a str>,
    foot_forward: Option<&'a str>,
    foot_backward: Option<&'a str>,
    barrier: Option<&'a str>,
    relation_type: Option<&'a str>,
    restriction_foot: Option<&'a str>,
    restriction_foot_conditional: Option<&'a str>,
}

impl<'a> Tags<'a> {
    fn read(tags: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut result = Self::default();
        for (key, value) in tags {
            match key {
                "highway" => result.highway = Some(value),
                "railway" => result.railway = Some(value),
                "foot" => result.foot = Some(value),
                "access" => result.access = Some(value),
                "foot:conditional" => result.foot_conditional = Some(value),
                "access:conditional" => result.access_conditional = Some(value),
                "opening_hours" => result.opening_hours = Some(value),
                "area" => result.area = Some(value),
                "construction" => result.construction = Some(value),
                "indoor" => result.indoor = Some(value),
                "conveying" => result.conveying = Some(value),
                "oneway:foot" => result.oneway_foot = Some(value),
                "oneway" => result.oneway = Some(value),
                "oneway:foot:conditional" => result.oneway_foot_conditional = Some(value),
                "foot:forward:conditional" => result.foot_forward_conditional = Some(value),
                "foot:backward:conditional" => result.foot_backward_conditional = Some(value),
                "foot:forward" => result.foot_forward = Some(value),
                "foot:backward" => result.foot_backward = Some(value),
                "barrier" => result.barrier = Some(value),
                "type" => result.relation_type = Some(value),
                "restriction:foot" => result.restriction_foot = Some(value),
                "restriction:foot:conditional" => result.restriction_foot_conditional = Some(value),
                _ => {}
            }
        }
        result
    }
}

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn allowed(value: &str) -> bool {
    matches!(value, "yes" | "designated" | "permissive" | "official")
}

fn access(tags: &Tags<'_>) -> bool {
    !present(tags.foot_conditional)
        && !present(tags.access_conditional)
        && !present(tags.opening_hours)
        && allowed(tags.foot.or(tags.access).unwrap_or("yes"))
}

fn station(tags: &Tags<'_>) -> bool {
    matches!(tags.railway, Some("station" | "halt"))
}

fn highway(value: Option<&str>) -> bool {
    matches!(
        value,
        Some(
            "footway"
                | "path"
                | "pedestrian"
                | "steps"
                | "living_street"
                | "residential"
                | "service"
                | "unclassified"
                | "tertiary"
                | "tertiary_link"
                | "secondary"
                | "secondary_link"
                | "primary"
                | "primary_link"
                | "track"
        )
    )
}

fn flags(tags: &Tags<'_>) -> u8 {
    if !highway(tags.highway)
        || !access(tags)
        || tags.area == Some("yes")
        || present(tags.construction)
        || tags.indoor == Some("yes")
        || !matches!(tags.conveying, None | Some("no"))
        || tags.foot == Some("use_sidepath")
    {
        return 0;
    }
    if matches!(
        tags.highway,
        Some("primary" | "primary_link" | "secondary" | "secondary_link")
    ) && !tags.foot.is_some_and(allowed)
    {
        return 0;
    }
    if present(tags.oneway_foot_conditional)
        || present(tags.foot_forward_conditional)
        || present(tags.foot_backward_conditional)
        || (tags.oneway_foot.is_none()
            && matches!(
                tags.highway,
                Some("footway" | "path" | "pedestrian" | "steps")
            )
            && matches!(tags.oneway, Some("yes" | "1" | "-1")))
    {
        return 0;
    }
    let mut direction = match tags.oneway_foot {
        Some("yes" | "1") => 1,
        Some("-1") => 2,
        None | Some("no" | "0" | "false") => 3,
        _ => return 0,
    };
    if !allowed(tags.foot_forward.unwrap_or("yes")) {
        direction &= !1;
    }
    if !allowed(tags.foot_backward.unwrap_or("yes")) {
        direction &= !2;
    }
    direction
}

fn blocked(tags: &Tags<'_>) -> bool {
    !access(tags)
        || (tags
            .barrier
            .is_some_and(|value| !matches!(value, "no" | "entrance" | "bollard" | "kerb"))
            && !tags.foot.is_some_and(allowed))
}

#[derive(Clone, Copy)]
struct Bounds {
    original: [f64; 4],
    buffered: [f64; 4],
}

impl Bounds {
    fn new(original: [f64; 4]) -> Result<Self> {
        let [west, south, east, north] = original;
        if !original.iter().all(|n| n.is_finite())
            || !(-180.0..=180.0).contains(&west)
            || east > 180.0
            || west >= east
            || south < -80.0
            || north > 80.0
            || south >= north
        {
            return Err("Invalid bounds (latitude must be within ±80 degrees)".into());
        }
        let dy = 25000.0 / 110000.0;
        let dx = dy / south.abs().max(north.abs()).to_radians().cos();
        Ok(Self {
            original,
            buffered: [west - dx, south - dy, east + dx, north + dy],
        })
    }

    fn contains(&self, [lat, lon]: Point) -> bool {
        let [west, south, east, north] = self.buffered;
        (west..=east).contains(&lon) && (south..=north).contains(&lat)
    }
}

fn valid([lat, lon]: Point) -> bool {
    lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0
}

/// OSM's own fixed-point coordinates: [latitude, longitude] in 1e-7 degrees.
type Spot = [i32; 2];

/// Marks a referenced node the file does not contain; no valid latitude is this low.
const MISSING: Spot = [i32::MIN, 0];

fn degrees([lat, lon]: Spot) -> Point {
    [lat as f64 / 1e7, lon as f64 / 1e7]
}

/// Bounding box whose center stands for a station way or relation.
#[derive(Clone, Copy)]
struct Extent {
    min: Point,
    max: Point,
}

impl Extent {
    const EMPTY: Self = Self {
        min: [f64::INFINITY; 2],
        max: [f64::NEG_INFINITY; 2],
    };

    fn add(&mut self, [lat, lon]: Point) {
        self.min = [self.min[0].min(lat), self.min[1].min(lon)];
        self.max = [self.max[0].max(lat), self.max[1].max(lon)];
    }

    fn center(&self) -> Option<Point> {
        (self.min[0] <= self.max[0]).then(|| {
            [
                (self.min[0] + self.max[0]) / 2.0,
                (self.min[1] + self.max[1]) / 2.0,
            ]
        })
    }
}

struct Way {
    id: i64,
    direction: u8,
    station: bool,
    /// Number of consecutive entries this way owns in its block's `refs`.
    refs: usize,
}

/// Ways kept from one block, with their node ids stored back to back.
struct WayBlock {
    ways: Vec<Way>,
    refs: Vec<i64>,
}

struct WayId(i64);

impl Serialize for WayId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(itoa::Buffer::new().format(self.0))
    }
}

#[derive(Serialize)]
struct Edge(u32, u32, WayId, u8);

#[derive(Serialize)]
struct Graph<'a> {
    version: u8,
    region: &'a str,
    #[serde(rename = "dataVersion")]
    data_version: &'a str,
    bounds: [f64; 4],
    nodes: Vec<Point>,
    edges: Vec<Edge>,
    stations: Vec<Point>,
}

impl Graph<'_> {
    // Keep these limits aligned with WalkingGraph in src/lib/server/routing/graph.ts.
    // Validate before publication so unsupported data cannot replace a working graph.
    fn validate(&self) -> Result<()> {
        if self.edges.is_empty() {
            return Err("No walkable edges found in this region".into());
        }
        for &point in self.nodes.iter().chain(&self.stations) {
            if !valid(point) || point[0].abs() > 85.0 {
                return Err(
                    "Invalid graph coordinate (latitude must be within ±85 degrees)".into(),
                );
            }
        }
        for Edge(from, to, way, _) in &self.edges {
            let [lat1, lon1] = self.nodes[*from as usize];
            let [lat2, lon2] = self.nodes[*to as usize];
            let a = ((lat2 - lat1).to_radians() / 2.0).sin().powi(2)
                + lat1.to_radians().cos()
                    * lat2.to_radians().cos()
                    * ((lon2 - lon1).to_radians() / 2.0).sin().powi(2);
            let meters = 12_742_000.0 * a.sqrt().asin();
            if !(meters > 0.0 && meters <= 20_000.0) {
                return Err(format!(
                    "Invalid graph segment length on OSM way {}: {meters} meters",
                    way.0
                )
                .into());
            }
        }
        Ok(())
    }
}

/// Blobs holding each element type, in file order. A block may mix types, so a blob can be
/// listed more than once.
#[derive(Default)]
struct Sections {
    sorted: bool,
    nodes: Vec<ByteOffset>,
    ways: Vec<ByteOffset>,
    relations: Vec<ByteOffset>,
}

#[derive(Clone, Copy)]
struct Kinds {
    nodes: bool,
    ways: bool,
    relations: bool,
}

impl Kinds {
    fn of(block: &PrimitiveBlock) -> Self {
        let mut kinds = Self {
            nodes: false,
            ways: false,
            relations: false,
        };
        for group in block.groups() {
            kinds.nodes |= group.nodes().len() > 0 || group.dense_nodes().len() > 0;
            kinds.ways |= group.ways().len() > 0;
            kinds.relations |= group.relations().len() > 0;
        }
        kinds
    }
}

/// Decodes blobs on the pool's threads, one per thread at a time, and returns the results in
/// file order, which decides node numbering and so routing tie-breaks.
fn map_blobs<T: Send>(
    input: &Path,
    pool: &rayon::ThreadPool,
    offsets: &[ByteOffset],
    map: impl Fn(usize, PrimitiveBlock) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    pool.install(|| {
        offsets
            .par_iter()
            .enumerate()
            .with_max_len(1)
            .map_init(
                || BlobReader::seekable_from_path(input),
                |reader, (index, &offset)| {
                    let reader = reader.as_mut().map_err(|error| error.to_string())?;
                    map(index, reader.blob_from_offset(offset)?.to_primitiveblock()?)
                },
            )
            .collect()
    })
}

/// Sorts blobs by the elements they hold. Files declaring `Sort.Type_then_ID`, like Geofabrik's,
/// need only a few probes. Any other file needs a full scan: nothing outside a compressed block
/// says what it holds.
fn sections(input: &Path, pool: &rayon::ThreadPool) -> Result<Sections> {
    let mut reader = BlobReader::seekable_from_path(input)?;
    let mut headers = Vec::new();
    let mut blobs = Vec::new();
    while let Some(header) = reader.next_header_skip_blob() {
        let (header, offset) = header?;
        let offset = offset.ok_or("Missing PBF block offset")?;
        match header.blob_type() {
            BlobType::OsmHeader => headers.push(offset),
            BlobType::OsmData => blobs.push(offset),
            BlobType::Unknown(_) => {}
        }
    }
    // Skipping seeks past a blob without reading it, so a truncated one looks like the end.
    if reader.seek_raw(SeekFrom::Current(0))? != fs::metadata(input)?.len() {
        return Err("Truncated PBF file".into());
    }
    let mut result = Sections::default();
    for offset in headers {
        let header = reader.blob_from_offset(offset)?.to_headerblock()?;
        result.sorted = header
            .optional_features()
            .iter()
            .any(|feature| feature == "Sort.Type_then_ID");
    }
    if result.sorted {
        // First blob whose block matches, given that all later non-empty ones match too. An empty
        // block says nothing about which types have started, so judge by the next one that does.
        let mut first = |mut low: usize, matches: fn(Kinds) -> bool| -> Result<usize> {
            let mut high = blobs.len();
            let mut found = high;
            while low < high {
                let middle = low + (high - low) / 2;
                let mut probe = middle;
                let kinds = loop {
                    if probe == high {
                        break None;
                    }
                    let block = reader.blob_from_offset(blobs[probe])?.to_primitiveblock()?;
                    let kinds = Kinds::of(&block);
                    if kinds.nodes || kinds.ways || kinds.relations {
                        break Some(kinds);
                    }
                    probe += 1;
                };
                match kinds {
                    Some(kinds) if !matches(kinds) => low = probe + 1,
                    Some(_) => (high, found) = (middle, probe),
                    None => high = middle,
                }
            }
            Ok(found)
        };
        let ways = first(0, |kinds| kinds.ways || kinds.relations)?;
        let relations = first(ways, |kinds| kinds.relations)?;
        // The block where one type ends may also hold the next.
        let last = blobs.len();
        result.nodes = blobs[..last.min(ways + 1)].to_vec();
        result.ways = blobs[ways..last.min(relations + 1)].to_vec();
        result.relations = blobs[relations..].to_vec();
    } else {
        let kinds = map_blobs(input, pool, &blobs, |_, block| Ok(Kinds::of(&block)))?;
        for (&offset, kinds) in blobs.iter().zip(kinds) {
            if kinds.nodes {
                result.nodes.push(offset);
            }
            if kinds.ways {
                result.ways.push(offset);
            }
            if kinds.relations {
                result.relations.push(offset);
            }
        }
    }
    Ok(result)
}

/// A file that breaks its promised order would silently lose elements. In a pass over `count`
/// blocks, `earlier` types may only share the first block and `later` types only the last.
fn check_order(index: usize, count: usize, earlier: bool, later: bool) -> Result<()> {
    if (earlier && index != 0) || (later && index + 1 != count) {
        return Err("PBF elements are out of order in a file declared sorted".into());
    }
    Ok(())
}

#[derive(Default)]
struct RelationBlock {
    /// Members of each station relation.
    stations: Vec<Vec<(RelMemberType, i64)>>,
    excluded_ways: Vec<i64>,
}

struct NodeHit {
    index: u32,
    spot: Spot,
    blocked: bool,
}

/// Finds `id` in the sorted `ids`, starting where the previous lookup ended: blocks list nodes
/// in id order, so it is usually a step away. Any other order is still answered correctly.
fn seek(ids: &[i64], cursor: &mut usize, id: i64) -> Option<usize> {
    if *cursor > 0 && ids[*cursor - 1] >= id {
        *cursor = ids.partition_point(|&other| other < id);
    }
    let rest = &ids[*cursor..];
    *cursor += match rest.iter().take(16).position(|&other| other >= id) {
        Some(steps) => steps,
        None => rest.partition_point(|&other| other < id),
    };
    (ids.get(*cursor) == Some(&id)).then_some(*cursor)
}

struct Import {
    /// Sorted ids of all referenced nodes. Other node data is stored by position in this list,
    /// which replaces hash lookups with array indexing.
    ids: Vec<i64>,
    spots: Vec<Spot>,
    blocked: Vec<bool>,
    ways: Vec<WayBlock>,
    station_nodes: Vec<Point>,
    station_relations: usize,
    node_members: Vec<(i64, usize)>,
    way_members: HashMap<i64, Vec<usize>>,
    excluded_ways: HashSet<i64>,
}

impl Import {
    fn read(input: &Path, bounds: Bounds, pool: &rayon::ThreadPool) -> Result<Self> {
        let sections = sections(input, pool)?;
        let sorted = sections.sorted;

        // Relations precede way selection so untagged station members survive.
        let count = sections.relations.len();
        let relations = map_blobs(input, pool, &sections.relations, |index, block| {
            if sorted {
                let kinds = Kinds::of(&block);
                check_order(index, count, kinds.nodes || kinds.ways, false)?;
            }
            let mut result = RelationBlock::default();
            for relation in block.groups().flat_map(|group| group.relations()) {
                let tags = Tags::read(relation.tags());
                if station(&tags) {
                    result.stations.push(
                        relation
                            .members()
                            .map(|member| (member.member_type, member.member_id))
                            .collect(),
                    );
                }
                if tags.relation_type == Some("restriction:foot")
                    || present(tags.restriction_foot)
                    || present(tags.restriction_foot_conditional)
                {
                    result.excluded_ways.extend(
                        relation
                            .members()
                            .filter(|member| member.member_type == RelMemberType::Way)
                            .map(|member| member.member_id),
                    );
                }
            }
            Ok(result)
        })?;
        let mut station_relations = 0;
        let mut node_members = Vec::new();
        let mut way_members: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut excluded_ways = HashSet::new();
        for block in relations {
            excluded_ways.extend(block.excluded_ways);
            for members in block.stations {
                for (member_type, id) in members {
                    match member_type {
                        RelMemberType::Node => node_members.push((id, station_relations)),
                        RelMemberType::Way => {
                            way_members.entry(id).or_default().push(station_relations)
                        }
                        RelMemberType::Relation => {}
                    }
                }
                station_relations += 1;
            }
        }

        let count = sections.ways.len();
        let ways = map_blobs(input, pool, &sections.ways, |index, block| {
            if sorted {
                let kinds = Kinds::of(&block);
                check_order(index, count, kinds.nodes, kinds.relations)?;
            }
            let mut result = WayBlock {
                ways: Vec::new(),
                refs: Vec::new(),
            };
            for way in block.groups().flat_map(|group| group.ways()) {
                let tags = Tags::read(way.tags());
                let direction = flags(&tags);
                let is_station = station(&tags);
                if direction == 0 && !is_station && !way_members.contains_key(&way.id()) {
                    continue;
                }
                let start = result.refs.len();
                result.refs.extend(way.refs());
                result.ways.push(Way {
                    id: way.id(),
                    direction,
                    station: is_station,
                    refs: result.refs.len() - start,
                });
            }
            Ok(result)
        })?;

        let mut ids = Vec::with_capacity(
            node_members.len() + ways.iter().map(|block| block.refs.len()).sum::<usize>(),
        );
        ids.extend(node_members.iter().map(|&(id, _)| id));
        for block in &ways {
            ids.extend_from_slice(&block.refs);
        }
        pool.install(|| ids.par_sort_unstable());
        ids.dedup();
        ids.shrink_to_fit();
        if ids.len() >= UNNUMBERED as usize {
            return Err("Too many nodes".into());
        }

        // Scan every node block, not just way dependencies: standalone stations
        // also contribute to scoring.
        let count = sections.nodes.len();
        let nodes = map_blobs(input, pool, &sections.nodes, |index, block| {
            if sorted {
                let kinds = Kinds::of(&block);
                check_order(index, count, false, kinds.ways || kinds.relations)?;
            }
            let mut hits = Vec::new();
            let mut stations = Vec::new();
            let mut cursor = 0;
            let mut visit = |id, spot: Spot, tags: Tags| {
                if let Some(index) = seek(&ids, &mut cursor, id) {
                    hits.push(NodeHit {
                        index: index as u32,
                        spot,
                        blocked: blocked(&tags),
                    });
                }
                let point = degrees(spot);
                if station(&tags) && valid(point) && bounds.contains(point) {
                    stations.push(point);
                }
            };
            for group in block.groups() {
                for node in group.nodes() {
                    let spot = [node.decimicro_lat(), node.decimicro_lon()];
                    visit(node.id(), spot, Tags::read(node.tags()));
                }
                for node in group.dense_nodes() {
                    let spot = [node.decimicro_lat(), node.decimicro_lon()];
                    visit(node.id(), spot, Tags::read(node.tags()));
                }
            }
            Ok((hits, stations))
        })?;
        let mut spots = vec![MISSING; ids.len()];
        let mut blocked = vec![false; ids.len()];
        let mut station_nodes = Vec::new();
        for (hits, stations) in nodes {
            for hit in hits {
                blocked[hit.index as usize] |= hit.blocked;
                if valid(degrees(hit.spot)) {
                    spots[hit.index as usize] = hit.spot;
                }
            }
            station_nodes.extend(stations);
        }
        Ok(Self {
            ids,
            spots,
            blocked,
            ways,
            station_nodes,
            station_relations,
            node_members,
            way_members,
            excluded_ways,
        })
    }

    fn graph<'a>(
        self,
        bounds: Bounds,
        region: &'a str,
        version: &'a str,
        pool: &rayon::ThreadPool,
    ) -> (Graph<'a>, usize) {
        let position = |id: i64| self.ids.partition_point(|&other| other < id);
        let positions: Vec<Vec<u32>> = pool.install(|| {
            self.ways
                .par_iter()
                .map(|block| block.refs.iter().map(|&id| position(id) as u32).collect())
                .collect()
        });
        let point = |index: usize| {
            let spot = self.spots[index];
            (spot != MISSING).then(|| degrees(spot))
        };
        let mut stations = self.station_nodes;
        let mut relations = vec![Extent::EMPTY; self.station_relations];
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        // Output index of each node, assigned at its first use by an edge.
        let mut numbers = vec![UNNUMBERED; self.ids.len()];
        let mut number = |index: usize| {
            if numbers[index] == UNNUMBERED {
                numbers[index] = nodes.len() as u32;
                nodes.push(degrees(self.spots[index]));
            }
            numbers[index]
        };
        let mut incomplete = 0;
        for (block, positions) in self.ways.iter().zip(&positions) {
            let mut rest = positions.as_slice();
            for way in &block.ways {
                let (refs, tail) = rest.split_at(way.refs);
                rest = tail;
                let refs = refs.iter().map(|&index| index as usize);
                let members = self.way_members.get(&way.id);
                if way.station || members.is_some() {
                    let mut extent = Extent::EMPTY;
                    for point in refs.clone().filter_map(point) {
                        extent.add(point);
                        for &relation in members.into_iter().flatten() {
                            relations[relation].add(point);
                        }
                    }
                    if way.station {
                        stations.extend(extent.center().filter(|&point| bounds.contains(point)));
                    }
                }
                if way.direction == 0 {
                    continue;
                }
                if refs.clone().any(|index| point(index).is_none()) {
                    incomplete += 1;
                    continue;
                }
                if !refs.clone().filter_map(point).any(|p| bounds.contains(p))
                    || self.excluded_ways.contains(&way.id)
                {
                    continue;
                }
                for (from, to) in refs.clone().zip(refs.skip(1)) {
                    if self.blocked[from] || self.blocked[to] || self.spots[from] == self.spots[to]
                    {
                        continue;
                    }
                    edges.push(Edge(number(from), number(to), WayId(way.id), way.direction));
                }
            }
        }
        for (id, relation) in self.node_members {
            if let Some(point) = point(position(id)) {
                relations[relation].add(point);
            }
        }
        stations.extend(
            relations
                .iter()
                .filter_map(Extent::center)
                .filter(|&point| bounds.contains(point)),
        );
        (
            Graph {
                version: 1,
                region,
                data_version: version,
                bounds: bounds.original,
                nodes,
                edges,
                stations,
            },
            incomplete,
        )
    }
}

/// Marks a node no edge has used yet.
const UNNUMBERED: u32 = u32::MAX;

/// Eight workers by default: each holds a decoded block in memory. Respects Rayon's standard
/// override for smaller machines and single-thread regression measurements.
fn thread_pool() -> Result<rayon::ThreadPool> {
    let threads = std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(8)));
    Ok(rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?)
}

struct Args {
    input: PathBuf,
    output: PathBuf,
    region: String,
    bounds: Bounds,
}

fn args() -> Result<Args> {
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(args.next().ok_or("Expected input.osm.pbf")?);
    let output = PathBuf::from(args.next().ok_or("Expected output.json")?);
    let mut region = None;
    let mut bounds = None;
    while let Some(option) = args.next() {
        match option.as_str() {
            "--region" => region = Some(args.next().ok_or("Missing --region value")?),
            "--bounds" => {
                let mut values = [0.0; 4];
                for value in &mut values {
                    *value = args.next().ok_or("Missing --bounds value")?.parse()?;
                }
                bounds = Some(Bounds::new(values)?);
            }
            _ => return Err(format!("Unknown option: {option}").into()),
        }
    }
    Ok(Args {
        input,
        output,
        region: region
            .filter(|value| !value.is_empty())
            .ok_or("Missing or empty --region")?,
        bounds: bounds.ok_or("Missing --bounds")?,
    })
}

fn digest(input: &Path) -> Result<String> {
    let mut source = BufReader::new(File::open(input)?);
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn validate_paths(input: &Path, output: &Path) -> Result<()> {
    let input = fs::canonicalize(input)?;
    let output = match fs::canonicalize(output) {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if input == output {
        return Err("Input and output must be different files".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let input = fs::metadata(input)?;
        let output = fs::metadata(output)?;
        if input.dev() == output.dev() && input.ino() == output.ino() {
            return Err("Input and output must be different files".into());
        }
    }
    Ok(())
}

fn write_graph(path: &Path, graph: &Graph<'_>) -> Result<u64> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let filename = path.file_name().ok_or("Expected an output filename")?;
    let mut attempt = 0u64;
    let (temporary, file) = loop {
        let mut name = filename.to_os_string();
        name.push(format!(".{}.{attempt}.tmp", std::process::id()));
        let temporary = path.with_file_name(name);
        match File::options()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        let mut output = BufWriter::new(file);
        serde_json::to_writer(&mut output, graph)?;
        output.flush()?;
        let bytes = output.get_ref().metadata()?.len();
        drop(output);
        fs::rename(&temporary, path)?;
        Ok(bytes)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn run() -> Result<()> {
    let args = args()?;
    if args
        .input
        .extension()
        .is_none_or(|extension| extension != "pbf")
    {
        return Err("Rust graph builder accepts OSM PBF input only".into());
    }
    validate_paths(&args.input, &args.output)?;
    let pool = thread_pool()?;
    let (source_hash, imported) = pool.join(
        || digest(&args.input),
        || Import::read(&args.input, args.bounds, &pool),
    );
    let (source_hash, imported) = (source_hash?, imported?);
    let policy_hash = format!("{:x}", Sha256::digest(include_bytes!("main.rs")));
    let version = format!("{}-{}", &source_hash[..16], &policy_hash[..12]);
    let (graph, incomplete) = imported.graph(args.bounds, &args.region, &version, &pool);
    graph.validate()?;
    let bytes = write_graph(&args.output, &graph)?;
    println!(
        "{}",
        serde_json::json!({
            "nodes": graph.nodes.len(),
            "segments": graph.edges.len(),
            "stations": graph.stations.len(),
            "incompleteWaysSkipped": incomplete,
            "dataVersion": version,
            "bytes": bytes,
        })
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pedestrian_policy() {
        fn tags<'a>(pairs: &'a [(&'a str, &'a str)]) -> Tags<'a> {
            Tags::read(pairs.iter().copied())
        }
        assert_eq!(
            flags(&tags(&[("highway", "residential"), ("oneway", "yes")])),
            3
        );
        assert_eq!(
            flags(&tags(&[("highway", "footway"), ("oneway:foot", "yes")])),
            1
        );
        assert_eq!(
            flags(&tags(&[("highway", "footway"), ("oneway", "yes")])),
            0
        );
        assert_eq!(
            flags(&tags(&[("highway", "footway"), ("foot:backward", "no")])),
            1
        );
        assert_eq!(
            flags(&tags(&[("highway", "path"), ("access", "private")])),
            0
        );
        assert_eq!(flags(&tags(&[("highway", "path"), ("foot", "yes")])), 3);
        assert_eq!(flags(&tags(&[("highway", "footway"), ("area", "yes")])), 0);
        assert_eq!(
            flags(&tags(&[
                ("highway", "footway"),
                ("foot:conditional", "yes @ (Mo-Fr)")
            ])),
            0
        );
        assert!(blocked(&tags(&[
            ("barrier", "gate"),
            ("access", "private")
        ])));
        assert!(!blocked(&tags(&[("barrier", "gate"), ("foot", "yes")])));
    }
    #[test]
    fn station_relation_includes_untagged_way_and_node_members() {
        let importer = Import {
            ids: vec![1, 2, 3],
            spots: vec![
                [525000000, 134000000],
                [526000000, 136000000],
                [527000000, 137000000],
            ],
            blocked: vec![false; 3],
            ways: vec![WayBlock {
                ways: vec![
                    Way {
                        id: 10,
                        direction: 0,
                        station: false,
                        refs: 2,
                    },
                    Way {
                        id: 11,
                        direction: 3,
                        station: false,
                        refs: 2,
                    },
                ],
                refs: vec![1, 2, 1, 3],
            }],
            station_nodes: Vec::new(),
            station_relations: 1,
            node_members: vec![(3, 0)],
            way_members: HashMap::from([(10, vec![0])]),
            excluded_ways: HashSet::new(),
        };
        let (graph, incomplete) = importer.graph(
            Bounds::new([13.0, 52.0, 14.0, 53.0]).unwrap(),
            "fixture",
            "fixture",
            &thread_pool().unwrap(),
        );
        assert_eq!(incomplete, 0);
        assert_eq!(graph.edges.len(), 1);
        assert_eq!(graph.stations.len(), 1);
        assert!((graph.stations[0][0] - 52.6).abs() < 1e-10);
        assert!((graph.stations[0][1] - 13.55).abs() < 1e-10);
    }

    #[test]
    fn seek_finds_ids_in_any_order() {
        let ids: Vec<i64> = (0..100).map(|n| n * 3 - 30).collect();
        let mut cursor = 0;
        for id in [0, 1, 3, 270, -30, -31, 267, 268, 269, 3, 1000, -30, 27, 27] {
            assert_eq!(seek(&ids, &mut cursor, id), ids.binary_search(&id).ok());
        }
    }
}
