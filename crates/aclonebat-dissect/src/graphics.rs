//! Aggregation of vector paths into a small number of `Graphic` nodes.

use aclonebat_pde::{PathElement, Rect};
use rstar::{AABB, RTree, RTreeObject};

use crate::{DomNode, NodeKind, UnionFind, area};

/// Paths whose boxes are at most this far apart (pt) join one graphic.
const CLUSTER_GAP: f32 = 4.0;
/// Maximum number of graphic nodes per page.
pub(crate) const MAX_GRAPHICS: usize = 64;
/// Paths covering at least this fraction of the page stay their own graphic
/// (a page frame must not swallow every shape inside it).
const LARGE_PATH_RATIO: f32 = 0.5;
/// Fill-only paths covering at least this fraction of the page are
/// backgrounds and are dropped.
const BACKGROUND_RATIO: f32 = 0.9;

/// True for fill-only paths covering (almost) the whole visible page.
pub(crate) fn is_page_background(path: &PathElement, view_box: Rect) -> bool {
    let page_area = area(view_box);
    path.filled
        && !path.stroked
        && page_area > 0.0
        && crate::intersection_area(path.bbox, view_box) >= page_area * BACKGROUND_RATIO
}

struct PathBox {
    idx: usize,
    envelope: AABB<[f32; 2]>,
}

impl RTreeObject for PathBox {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

fn expanded_envelope(bbox: Rect, margin: f32) -> AABB<[f32; 2]> {
    AABB::from_corners(
        [bbox.x0 - margin, bbox.y0 - margin],
        [bbox.x1 + margin, bbox.y1 + margin],
    )
}

/// Paths drawn inside one Form XObject only cluster with each other (their
/// op index is the shared page-level `Do`); page paths cluster freely.
fn cluster_key(path: &PathElement) -> Option<usize> {
    path.in_form.then_some(path.op_index)
}

struct Cluster {
    bbox: Rect,
    ops: Vec<usize>,
}

/// Clusters paths by proximity into at most `MAX_GRAPHICS` graphic nodes.
/// Each node's `source_op_indices` are the members' paint op indices (the
/// `Do` index for paths inside Form XObjects), sorted and deduplicated.
pub(crate) fn graphic_nodes(paths: &[&PathElement], view_box: Rect) -> Vec<DomNode> {
    if paths.is_empty() {
        return Vec::new();
    }
    let large_area = area(view_box) * LARGE_PATH_RATIO;
    let is_large = |path: &PathElement| large_area > 0.0 && area(path.bbox) >= large_area;
    let half_gap = CLUSTER_GAP / 2.0;
    let tree = RTree::bulk_load(
        paths
            .iter()
            .enumerate()
            .map(|(idx, path)| PathBox {
                idx,
                envelope: expanded_envelope(path.bbox, half_gap),
            })
            .collect(),
    );

    let mut uf = UnionFind::new(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        if is_large(path) {
            continue;
        }
        let envelope = expanded_envelope(path.bbox, half_gap);
        for other in tree.locate_in_envelope_intersecting(&envelope) {
            let candidate = paths[other.idx];
            if other.idx != idx
                && !is_large(candidate)
                && cluster_key(candidate) == cluster_key(path)
            {
                uf.union(idx, other.idx);
            }
        }
    }

    let mut clusters: Vec<Cluster> = Vec::new();
    let mut root_to_cluster = vec![usize::MAX; paths.len()];
    for (idx, path) in paths.iter().enumerate() {
        let root = uf.find(idx);
        if root_to_cluster[root] == usize::MAX {
            root_to_cluster[root] = clusters.len();
            clusters.push(Cluster {
                bbox: path.bbox,
                ops: Vec::new(),
            });
        }
        let cluster = &mut clusters[root_to_cluster[root]];
        cluster.bbox = cluster.bbox.union(path.bbox);
        // Form XObject paint is addressed by the page-level `Do`, so it is
        // read-only and contributes no editable op index.
        if !path.in_form {
            cluster.ops.push(path.op_index);
        }
    }

    let clusters = cap_clusters(clusters);
    clusters
        .into_iter()
        .map(|mut cluster| {
            cluster.ops.sort_unstable();
            cluster.ops.dedup();
            DomNode {
                id: String::new(),
                kind: NodeKind::Graphic,
                bbox: cluster.bbox,
                text: None,
                cells: None,
                style: None,
                source_op_indices: cluster.ops,
            }
        })
        .collect()
}

/// Keeps the `MAX_GRAPHICS` largest clusters and merges every smaller one
/// into the kept cluster with the nearest center.
fn cap_clusters(mut clusters: Vec<Cluster>) -> Vec<Cluster> {
    if clusters.len() <= MAX_GRAPHICS {
        return clusters;
    }
    clusters.sort_by(|a, b| area(b.bbox).total_cmp(&area(a.bbox)));
    let overflow = clusters.split_off(MAX_GRAPHICS);
    let center = |r: Rect| ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
    for small in overflow {
        let (sx, sy) = center(small.bbox);
        let nearest = clusters.iter_mut().min_by(|a, b| {
            let (ax, ay) = center(a.bbox);
            let (bx, by) = center(b.bbox);
            let da = (ax - sx).powi(2) + (ay - sy).powi(2);
            let db = (bx - sx).powi(2) + (by - sy).powi(2);
            da.total_cmp(&db)
        });
        if let Some(target) = nearest {
            target.bbox = target.bbox.union(small.bbox);
            target.ops.extend(small.ops);
        }
    }
    clusters
}
