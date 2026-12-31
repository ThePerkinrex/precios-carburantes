//! A route's geometry with the distance and time along it.

use geo::{Closest, ClosestPoint, Distance, Haversine, Line, Point};
use geo_types::Coord;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use super::Route;

struct IndexedSegment {
    idx: usize,
    a: Coord<f64>,
    b: Coord<f64>,
}

impl RTreeObject for IndexedSegment {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(
            [self.a.x.min(self.b.x), self.a.y.min(self.b.y)],
            [self.a.x.max(self.b.x), self.a.y.max(self.b.y)],
        )
    }
}

impl PointDistance for IndexedSegment {
    fn distance_2(&self, point: &[f64; 2]) -> f64 {
        let p = Point::new(point[0], point[1]);
        let (closest, _) = closest_point_on_segment(p, self.a, self.b);
        let dx = closest.x() - point[0];
        let dy = closest.y() - point[1];
        dy.mul_add(dy, dx * dx)
    }
}

/// Finds the closest point on segment a->b to `p`, and the fraction `t` in [0,1]
/// along a->b where that closest point sits.
fn closest_point_on_segment(p: Point<f64>, a: Coord<f64>, b: Coord<f64>) -> (Point<f64>, f64) {
    let line = Line::new(a, b);

    let closest = match line.closest_point(&p) {
        Closest::Intersection(pt) | Closest::SinglePoint(pt) => pt,
        Closest::Indeterminate => Point::from(a),
    };

    let ab = (b.x - a.x, b.y - a.y);
    let ac = (closest.x() - a.x, closest.y() - a.y);
    let len2 = ab.1.mul_add(ab.1, ab.0 * ab.0);

    let t = if len2 > 0.0 {
        (ac.1.mul_add(ab.1, ac.0 * ab.0) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };

    (closest, t)
}

/// Where the route passes closest to a point.
#[derive(Debug, Clone, Copy)]
pub struct Position {
    pub distance_along: f64,
    pub duration: f64,
    pub distance_from_route: f64,
}

/// A point of the route.
#[derive(Debug, Clone, Copy)]
pub struct RoutePoint {
    pub coord: Coord<f64>,
    pub distance_along: f64,
    pub duration: f64,
}

pub struct RouteLine {
    points: Vec<Coord<f64>>, // (lon, lat)
    /// Distance and duration from the start to each point.
    cum_dist: Vec<f64>,
    cum_dur: Vec<f64>,
    /// Distance along the route where each leg ends.
    leg_ends: Vec<f64>,
    tree: RTree<IndexedSegment>,
}

impl RouteLine {
    /// None if the route has no segments.
    pub fn new(route: &Route) -> Option<Self> {
        let points = route.geometry.0.clone();
        if points.len() < 2 {
            return None;
        }

        let mut cum_dist = vec![0.0; points.len()];
        let mut cum_dur = vec![0.0; points.len()];
        let mut leg_ends = Vec::with_capacity(route.legs.len());
        let (mut edges, mut distance, mut duration) = (0, 0.0, 0.0);
        for leg in &route.legs {
            for (d, t) in leg.annotation.distance.iter().zip(&leg.annotation.duration) {
                distance += d;
                duration += t;
                edges += 1;
                if edges < points.len() {
                    cum_dist[edges] = distance;
                    cum_dur[edges] = duration;
                }
            }
            leg_ends.push(distance);
        }
        if edges != points.len() - 1 {
            tracing::warn!(
                "annotation edge count ({edges}) != geometry edge count ({})",
                points.len() - 1
            );
            // Points without annotations add nothing.
            for i in edges + 1..points.len() {
                cum_dist[i] = distance;
                cum_dur[i] = duration;
            }
        }

        let tree = RTree::bulk_load(
            points
                .windows(2)
                .enumerate()
                .map(|(idx, w)| IndexedSegment {
                    idx,
                    a: w[0],
                    b: w[1],
                })
                .collect(),
        );

        Some(Self {
            points,
            cum_dist,
            cum_dur,
            leg_ends,
            tree,
        })
    }

    pub fn points(&self) -> &[Coord<f64>] {
        &self.points
    }

    pub fn locate(&self, p: Point<f64>) -> Option<Position> {
        let nearest = self.tree.nearest_neighbor([p.x(), p.y()])?;
        let (closest, t) = closest_point_on_segment(p, nearest.a, nearest.b);
        Some(Position {
            distance_along: interpolate(&self.cum_dist, nearest.idx, t),
            duration: interpolate(&self.cum_dur, nearest.idx, t),
            distance_from_route: Haversine.distance(p, closest),
        })
    }

    /// The points `window` meters before and after a position, without leaving
    /// the leg it's on: past a waypoint, a detour could skip the waypoint.
    pub fn around(&self, distance_along: f64, window: f64) -> (RoutePoint, RoutePoint) {
        // The route's very end is still on the last leg.
        let leg = self
            .leg_ends
            .partition_point(|&end| end <= distance_along)
            .min(self.leg_ends.len().saturating_sub(1));
        let start = if leg == 0 {
            0.0
        } else {
            self.leg_ends[leg - 1]
        };
        let end = self.leg_ends.get(leg).copied().unwrap_or(0.0);
        (
            self.at((distance_along - window).max(start)),
            self.at((distance_along + window).min(end)),
        )
    }

    fn at(&self, distance: f64) -> RoutePoint {
        // The segment it falls in; the last one for the route's end.
        let i = self
            .cum_dist
            .partition_point(|&d| d <= distance)
            .clamp(1, self.points.len() - 1)
            - 1;
        let edge = self.cum_dist[i + 1] - self.cum_dist[i];
        let t = if edge > 0.0 {
            ((distance - self.cum_dist[i]) / edge).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (a, b) = (self.points[i], self.points[i + 1]);
        RoutePoint {
            coord: a + (b - a) * t,
            distance_along: interpolate(&self.cum_dist, i, t),
            duration: interpolate(&self.cum_dur, i, t),
        }
    }
}

/// A cumulative total at the fraction `t` of segment `i`.
fn interpolate(cumulative: &[f64], i: usize, t: f64) -> f64 {
    t.mul_add(cumulative[i + 1] - cumulative[i], cumulative[i])
}

#[cfg(test)]
mod tests {
    use geo_types::LineString;

    use super::*;
    use crate::api::route::{OSMRAnnotation, OSMRLeg};

    /// Four segments along the equator, 1000 m and 100 s each, in two legs.
    fn line() -> RouteLine {
        let leg = || OSMRLeg {
            duration: 200.0,
            distance: 2000.0,
            annotation: OSMRAnnotation {
                distance: vec![1000.0; 2],
                duration: vec![100.0; 2],
            },
        };
        RouteLine::new(&Route {
            geometry: LineString::from(vec![
                (0.0, 0.0),
                (0.01, 0.0),
                (0.02, 0.0),
                (0.03, 0.0),
                (0.04, 0.0),
            ]),
            duration: 400.0,
            distance: 4000.0,
            legs: vec![leg(), leg()],
        })
        .unwrap()
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn locates_the_closest_point() {
        let pos = line().locate(Point::new(0.015, 0.001)).unwrap();
        close(pos.distance_along, 1500.0);
        close(pos.duration, 150.0);
        assert!((pos.distance_from_route - 111.2).abs() < 0.5);
    }

    #[test]
    fn around_interpolates() {
        let (before, after) = line().around(1200.0, 500.0);
        close(before.distance_along, 700.0);
        close(before.duration, 70.0);
        close(before.coord.x, 0.007);
        close(after.distance_along, 1700.0);
        close(after.coord.x, 0.017);
    }

    #[test]
    fn around_stays_on_the_leg_and_the_route() {
        for (position, start, end) in [
            (1500.0, 0.0, 2000.0),
            (2500.0, 2000.0, 4000.0),
            (4000.0, 2000.0, 4000.0),
        ] {
            let (before, after) = line().around(position, 10_000.0);
            close(before.distance_along, start);
            close(after.distance_along, end);
            close(after.coord.x, end / 100_000.0);
        }
    }
}
