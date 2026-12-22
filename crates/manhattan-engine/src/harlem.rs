//! Harlem road network engine: named roads (`Autobahn`, `Bundesstrasse`, `Strasse`),
//! access points, carriageways, and Dijkstra/A* routing for long trips.
//!
//! Ported from Java `dev.harlem.*` (`RoadDb`, `HarlemRouter`, `RoutePlan`).

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RoadClass {
    Autobahn,
    Bundesstrasse,
    Strasse,
}

impl RoadClass {
    /// Cost multiplier per block compared with open-ground walking (1.0).
    pub fn default_factor(self) -> f64 {
        match self {
            RoadClass::Autobahn => 0.55,
            RoadClass::Bundesstrasse => 0.70,
            RoadClass::Strasse => 0.85,
        }
    }

    pub fn allow_free_entry(self) -> bool {
        matches!(self, RoadClass::Strasse)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SegmentStatus {
    #[default]
    Open,
    Degraded,
    Maintenance,
    Closed,
}

impl SegmentStatus {
    pub fn routable(self) -> bool {
        self == SegmentStatus::Open
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AccessKind {
    On,
    Off,
    #[default]
    Both,
}

impl AccessKind {
    pub fn entry(self) -> bool {
        self != AccessKind::Off
    }
    pub fn exit(self) -> bool {
        self != AccessKind::On
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vec3i {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl Vec3i {
    pub fn new(x: i32, y: i32, z: i32) -> Self {
        Self { x, y, z }
    }

    pub fn dist(&self, other: &Vec3i) -> f64 {
        let dx = (self.x - other.x) as f64;
        let dy = (self.y - other.y) as f64;
        let dz = (self.z - other.z) as f64;
        (dx * dx + dy * dy + dz * dz).sqrt()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Segment {
    #[serde(default = "default_width")]
    pub width: i32,
    #[serde(default = "default_headroom")]
    pub headroom: i32,
    #[serde(default)]
    pub status: SegmentStatus,
}

fn default_width() -> i32 {
    3
}

fn default_headroom() -> i32 {
    3
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessPoint {
    pub id: String,
    pub vertex_index: usize,
    #[serde(default)]
    pub kind: AccessKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Carriageway {
    pub id: String,
    #[serde(default)]
    pub one_way: bool,
    pub vertices: Vec<Vec3i>,
    #[serde(default)]
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub access_points: Vec<AccessPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Road {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub road_class: RoadClass,
    #[serde(default)]
    pub factor: Option<f64>,
    #[serde(default)]
    pub carriageways: Vec<Carriageway>,
}

impl Road {
    pub fn cost_factor(&self) -> f64 {
        self.factor
            .unwrap_or_else(|| self.road_class.default_factor())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub from_road: String,
    pub from_carriageway: String,
    pub from_vertex: usize,
    pub to_road: String,
    pub to_carriageway: String,
    pub to_vertex: usize,
    #[serde(default = "default_link_cost")]
    pub cost_factor: f64,
}

fn default_link_cost() -> f64 {
    0.8
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoadDb {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub roads: Vec<Road>,
    #[serde(default)]
    pub links: Vec<Link>,
}

fn default_schema() -> u32 {
    1
}

impl RoadDb {
    pub fn from_json(raw: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(raw)?)
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteStep {
    pub pos: (i32, i32, i32),
    pub road_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutePlan {
    pub steps: Vec<RouteStep>,
    pub total_cost: f64,
    pub used_road: bool,
}

#[derive(Clone, Copy)]
struct HeapEntry {
    cost: f64,
    node: usize,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits() && self.node == other.node
    }
}
impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other.cost.total_cmp(&self.cost)
    }
}

/// Plan the cheapest route between `start` and `goal` using open roads in `db`,
/// falling back to a direct off-road leg if no road route beats walking straight.
pub fn plan_route(db: &RoadDb, start: Vec3i, goal: Vec3i) -> RoutePlan {
    let direct_cost = start.dist(&goal);
    if db.roads.is_empty() {
        return RoutePlan {
            steps: vec![
                RouteStep {
                    pos: (start.x, start.y, start.z),
                    road_id: None,
                },
                RouteStep {
                    pos: (goal.x, goal.y, goal.z),
                    road_id: None,
                },
            ],
            total_cost: direct_cost,
            used_road: false,
        };
    }

    // Build graph nodes: 0 = start, 1 = goal, 2.. = carriageway vertices.
    let mut coords: Vec<Vec3i> = vec![start.clone(), goal.clone()];
    let mut node_road: Vec<Option<String>> = vec![None, None];
    let mut key_to_node: HashMap<(String, String, usize), usize> = HashMap::new();
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(), Vec::new()];

    let add_edge = |adj: &mut Vec<Vec<(usize, f64)>>, u: usize, v: usize, w: f64| {
        adj[u].push((v, w));
    };

    // Direct off-road option from start -> goal.
    add_edge(&mut adj, 0, 1, direct_cost);

    for road in &db.roads {
        let factor = road.cost_factor();
        let free_entry = road.road_class.allow_free_entry();
        for cw in &road.carriageways {
            let mut prev_node: Option<usize> = None;
            for (vi, v) in cw.vertices.iter().enumerate() {
                let id = coords.len();
                coords.push(v.clone());
                node_road.push(Some(road.id.clone()));
                adj.push(Vec::new());
                key_to_node.insert((road.id.clone(), cw.id.clone(), vi), id);

                let can_enter = free_entry
                    || cw
                        .access_points
                        .iter()
                        .any(|ap| ap.vertex_index == vi && ap.kind.entry());
                let can_exit = free_entry
                    || cw
                        .access_points
                        .iter()
                        .any(|ap| ap.vertex_index == vi && ap.kind.exit());

                if can_enter {
                    add_edge(&mut adj, 0, id, start.dist(v));
                }
                if can_exit {
                    add_edge(&mut adj, id, 1, v.dist(&goal));
                }

                if let Some(p) = prev_node {
                    let seg_ok = cw.segments.get(vi - 1).is_none_or(|s| s.status.routable());
                    if seg_ok {
                        let w = coords[p].dist(v) * factor;
                        add_edge(&mut adj, p, id, w);
                        if !cw.one_way {
                            add_edge(&mut adj, id, p, w);
                        }
                    }
                }
                prev_node = Some(id);
            }
        }
    }

    for link in &db.links {
        let from = key_to_node.get(&(
            link.from_road.clone(),
            link.from_carriageway.clone(),
            link.from_vertex,
        ));
        let to = key_to_node.get(&(
            link.to_road.clone(),
            link.to_carriageway.clone(),
            link.to_vertex,
        ));
        if let (Some(&u), Some(&v)) = (from, to) {
            let w = coords[u].dist(&coords[v]) * link.cost_factor;
            add_edge(&mut adj, u, v, w);
        }
    }

    // Dijkstra from 0 -> 1.
    let n = coords.len();
    let mut dist = vec![f64::INFINITY; n];
    let mut prev = vec![usize::MAX; n];
    let mut heap = BinaryHeap::new();
    dist[0] = 0.0;
    heap.push(HeapEntry { cost: 0.0, node: 0 });

    while let Some(HeapEntry { cost, node }) = heap.pop() {
        if cost > dist[node] {
            continue;
        }
        if node == 1 {
            break;
        }
        for &(next, w) in &adj[node] {
            let nc = cost + w;
            if nc < dist[next] {
                dist[next] = nc;
                prev[next] = node;
                heap.push(HeapEntry {
                    cost: nc,
                    node: next,
                });
            }
        }
    }

    if !dist[1].is_finite() {
        return RoutePlan {
            steps: vec![
                RouteStep {
                    pos: (start.x, start.y, start.z),
                    road_id: None,
                },
                RouteStep {
                    pos: (goal.x, goal.y, goal.z),
                    road_id: None,
                },
            ],
            total_cost: direct_cost,
            used_road: false,
        };
    }

    let mut path = Vec::new();
    let mut cur = 1usize;
    while cur != usize::MAX {
        let c = &coords[cur];
        path.push(RouteStep {
            pos: (c.x, c.y, c.z),
            road_id: node_road[cur].clone(),
        });
        cur = prev[cur];
    }
    path.reverse();
    let used_road = path.iter().any(|s| s.road_id.is_some());
    RoutePlan {
        steps: path,
        total_cost: dist[1],
        used_road,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autobahn_beats_direct_walk_when_cheaper() {
        let db = RoadDb {
            schema: 1,
            revision: 1,
            roads: vec![Road {
                id: "A1".into(),
                name: "North-South".into(),
                road_class: RoadClass::Autobahn,
                factor: None,
                carriageways: vec![Carriageway {
                    id: "nb".into(),
                    one_way: true,
                    vertices: vec![Vec3i::new(0, 64, 0), Vec3i::new(0, 64, 200)],
                    segments: vec![Segment::default()],
                    access_points: vec![
                        AccessPoint {
                            id: "on".into(),
                            vertex_index: 0,
                            kind: AccessKind::On,
                        },
                        AccessPoint {
                            id: "off".into(),
                            vertex_index: 1,
                            kind: AccessKind::Off,
                        },
                    ],
                }],
            }],
            links: Vec::new(),
        };

        let plan = plan_route(&db, Vec3i::new(5, 64, 0), Vec3i::new(5, 64, 200));
        assert!(plan.used_road);
        assert!(plan.total_cost < 130.0);
        assert_eq!(plan.steps.len(), 4);
    }

    #[test]
    fn closed_segment_falls_back_to_direct() {
        let db = RoadDb {
            schema: 1,
            revision: 1,
            roads: vec![Road {
                id: "S1".into(),
                name: "Closed lane".into(),
                road_class: RoadClass::Strasse,
                factor: None,
                carriageways: vec![Carriageway {
                    id: "main".into(),
                    one_way: false,
                    vertices: vec![Vec3i::new(0, 64, 0), Vec3i::new(0, 64, 100)],
                    segments: vec![Segment {
                        width: 3,
                        headroom: 3,
                        status: SegmentStatus::Closed,
                    }],
                    access_points: Vec::new(),
                }],
            }],
            links: Vec::new(),
        };
        let plan = plan_route(&db, Vec3i::new(0, 64, 0), Vec3i::new(0, 64, 100));
        assert!(!plan.used_road);
        assert_eq!(plan.steps.len(), 2);
        let raw = db.to_json().unwrap();
        let parsed = RoadDb::from_json(&raw).unwrap();
        assert_eq!(parsed.roads.len(), 1);
    }
}
