//! Aggregation of leftover vector paths into a bounded set of `Graphic` nodes.

use rstar::{AABB, RTree, RTreeObject};

use super::{Content, DomNode, PathRef, UnionFind};
use crate::Rect;

/// Paths at most this far apart (pt) join one graphic.
const CLUSTER_GAP: f32 = 4.0;
const MAX_GRAPHICS: usize = 64;
/// Paths covering half the page stay their own graphic (a frame must not
/// swallow everything inside it).
const LARGE_RATIO: f32 = 0.5;
/// Fill-only paths covering 90% of the page are backgrounds and are dropped.
const BACKGROUND_RATIO: f32 = 0.9;

pub(crate) fn is_background(path: &PathRef, view: Rect) -> bool {
    path.paint.fills()
        && !path.paint.strokes()
        && view.area() > 0.0
        && path.bbox.overlap_area(view) >= view.area() * BACKGROUND_RATIO
}

struct Boxed {
    index: usize,
    envelope: AABB<[f32; 2]>,
}

impl RTreeObject for Boxed {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

fn envelope(b: Rect) -> AABB<[f32; 2]> {
    let m = CLUSTER_GAP / 2.0;
    AABB::from_corners([b.x0 - m, b.y0 - m], [b.x1 + m, b.y1 + m])
}

/// Clusters nearby paths; paths inside one Form XObject only cluster together.
pub(crate) fn nodes(paths: &[&PathRef], view: Rect) -> Vec<DomNode> {
    let large = |p: &PathRef| view.area() > 0.0 && p.bbox.area() >= view.area() * LARGE_RATIO;
    let tree = RTree::bulk_load(
        paths.iter().enumerate().map(|(index, p)| Boxed { index, envelope: envelope(p.bbox) }).collect(),
    );
    let mut uf = UnionFind::new(paths.len());
    for (i, path) in paths.iter().enumerate().filter(|(_, p)| !large(p)) {
        for other in tree.locate_in_envelope_intersecting(&envelope(path.bbox)) {
            let candidate = paths[other.index];
            if !large(candidate) && candidate.form == path.form {
                uf.union(i, other.index);
            }
        }
    }
    let mut clusters: Vec<(Rect, Vec<usize>)> = Vec::new();
    let mut cluster_of = vec![usize::MAX; paths.len()];
    for (i, path) in paths.iter().enumerate() {
        let root = uf.find(i);
        if cluster_of[root] == usize::MAX {
            cluster_of[root] = clusters.len();
            clusters.push((path.bbox, Vec::new()));
        }
        let (bbox, ops) = &mut clusters[cluster_of[root]];
        *bbox = bbox.union(path.bbox);
        ops.extend_from_slice(&path.ops);
    }
    cap(clusters)
        .into_iter()
        .map(|(bbox, mut ops)| {
            ops.sort_unstable();
            ops.dedup();
            DomNode::new(String::new(), bbox, ops, Content::Graphic)
        })
        .collect()
}

/// Keeps the largest `MAX_GRAPHICS` clusters and folds each smaller one into
/// the kept cluster with the nearest center.
fn cap(mut clusters: Vec<(Rect, Vec<usize>)>) -> Vec<(Rect, Vec<usize>)> {
    if clusters.len() <= MAX_GRAPHICS {
        return clusters;
    }
    clusters.sort_by(|a, b| b.0.area().total_cmp(&a.0.area()));
    let overflow = clusters.split_off(MAX_GRAPHICS);
    let distance = |a: Rect, b: Rect| {
        let ((ax, ay), (bx, by)) = (a.center(), b.center());
        (ax - bx).powi(2) + (ay - by).powi(2)
    };
    for (bbox, ops) in overflow {
        if let Some(target) = clusters.iter_mut().min_by(|a, b| distance(a.0, bbox).total_cmp(&distance(b.0, bbox))) {
            target.0 = target.0.union(bbox);
            target.1.extend(ops);
        }
    }
    clusters
}
