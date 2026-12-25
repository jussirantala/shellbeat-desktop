//! Thin outline icons, drawn as strokes on a 24 x 24 grid.

use eframe::egui::{
    Color32, Mesh, Painter, Pos2, Rect, Shape, Stroke, Vec2, epaint::CubicBezierShape,
};
use std::f32::consts::{PI, TAU};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Play,
    Pause,
    Next,
    Previous,
    Shuffle,
    Repeat,
    RepeatOne,
    Queue,
    Playlist,
    Artist,
    Album,
    Source,
    Settings,
    Search,
    Note,
    Volume,
    Mute,
    Close,
    Back,
    More,
    Grip,
    Download,
    Lyrics,
    Add,
    Check,
    Warning,
    MiniPlayer,
    Grid,
}

impl Icon {
    pub const ALL: [Self; 28] = [
        Self::Play,
        Self::Pause,
        Self::Next,
        Self::Previous,
        Self::Shuffle,
        Self::Repeat,
        Self::RepeatOne,
        Self::Queue,
        Self::Playlist,
        Self::Artist,
        Self::Album,
        Self::Source,
        Self::Settings,
        Self::Search,
        Self::Note,
        Self::Volume,
        Self::Mute,
        Self::Close,
        Self::Back,
        Self::More,
        Self::Grip,
        Self::Download,
        Self::Lyrics,
        Self::Add,
        Self::Check,
        Self::Warning,
        Self::MiniPlayer,
        Self::Grid,
    ];

    /// Draws the outline into the largest square centred in `rect`.
    pub fn paint(self, painter: &Painter, rect: Rect, color: Color32) {
        let pen = Pen::new(painter, rect, color);
        let faint = pen.with_color(color.gamma_multiply(0.6));
        match self {
            Self::Play => pen.closed(&PLAY, 1.2),
            Self::Pause => {
                pen.rounded_rect([5.5, 4.0], [10.2, 20.0], 1.0);
                pen.rounded_rect([13.8, 4.0], [18.5, 20.0], 1.0);
            }
            Self::Next => {
                pen.closed(&NEXT, 1.0);
                pen.line(&[[17.8, 6.0], [17.8, 18.0]]);
            }
            Self::Previous => {
                pen.closed(&NEXT.map(|[x, y]| [24.0 - x, y]), 1.0);
                pen.line(&[[6.2, 6.0], [6.2, 18.0]]);
            }
            Self::Shuffle => {
                faint.curve([[2.5, 6.0], [8.0, 9.5], [9.0, 17.0], [15.5, 17.0]]);
                faint.closed(&[[15.5, 13.5], [21.5, 17.0], [15.5, 20.5]], 0.6);
                pen.curve([[2.5, 18.5], [8.0, 14.0], [9.0, 7.0], [15.5, 7.0]]);
                pen.closed(&[[15.5, 3.5], [21.5, 7.0], [15.5, 10.5]], 0.6);
            }
            Self::Repeat | Self::RepeatOne => {
                pen.closed(&[[9.8, 3.5], [16.0, 7.6], [9.8, 11.7]], 0.6);
                let mut path = vec![[16.0, 7.6]];
                path.extend(arc([15.8, 14.1], 6.5, -PI / 2.0, PI / 2.0));
                path.extend(arc([8.2, 14.1], 6.5, PI / 2.0, PI * 1.5));
                path.push([9.8, 7.6]);
                faint.line(&path);
                if self == Self::RepeatOne {
                    pen.line(&[[10.6, 14.3], [12.2, 13.2], [12.2, 18.6]]);
                }
            }
            Self::Queue => {
                pen.line(&[[3.0, 6.0], [21.0, 6.0]]);
                pen.line(&[[3.0, 11.5], [21.0, 11.5]]);
                pen.line(&[[3.0, 17.0], [11.5, 17.0]]);
                pen.closed(&[[15.0, 14.5], [21.0, 18.0], [15.0, 21.5]], 0.6);
            }
            Self::Playlist => {
                pen.line(&[[3.0, 6.0], [14.0, 6.0]]);
                pen.line(&[[3.0, 11.5], [14.0, 11.5]]);
                pen.line(&[[3.0, 17.0], [9.5, 17.0]]);
                pen.circle([15.0, 18.0], 2.6);
                pen.line(&[[17.6, 18.0], [17.6, 5.5], [21.5, 7.5]]);
            }
            Self::Artist => {
                pen.circle([12.0, 8.0], 4.3);
                pen.curve([[4.0, 20.5], [4.5, 13.2], [19.5, 13.2], [20.0, 20.5]]);
            }
            Self::Album => {
                pen.circle([12.0, 12.0], 9.0);
                pen.circle([12.0, 12.0], 2.6);
                faint.line(&arc([12.0, 12.0], 5.8, PI * 1.05, PI * 1.45));
            }
            Self::Source => {
                for y in [4.0, 13.0] {
                    pen.rounded_rect([3.0, y], [21.0, y + 7.0], 1.5);
                    pen.dot([7.0, y + 3.5], 1.0);
                    pen.line(&[[11.0, y + 3.5], [17.5, y + 3.5]]);
                }
            }
            Self::Settings => {
                let teeth: Vec<_> = (0..32)
                    .map(|i| {
                        let radius = if i % 4 < 2 { 9.4 } else { 7.2 };
                        polar([12.0, 12.0], radius, (i as f32 + 0.5) / 32.0 * TAU)
                    })
                    .collect();
                pen.closed(&teeth, 0.5);
                pen.circle([12.0, 12.0], 3.2);
            }
            Self::Search => {
                pen.circle([9.7, 9.7], 6.7);
                pen.closed(
                    &[[14.2, 15.6], [15.6, 14.2], [21.8, 20.4], [20.4, 21.8]],
                    0.7,
                );
            }
            Self::Note => {
                pen.circle([8.2, 18.0], 2.8);
                pen.line(&[[11.0, 18.0], [11.0, 3.5]]);
                pen.curve([[11.0, 3.5], [11.5, 7.5], [18.5, 7.5], [16.0, 13.5]]);
            }
            Self::Volume => {
                pen.closed(&SPEAKER, 0.8);
                pen.line(&arc([12.0, 12.0], 4.2, -0.8, 0.8));
                faint.line(&arc([12.0, 12.0], 8.2, -0.85, 0.85));
            }
            Self::Mute => {
                pen.closed(&SPEAKER, 0.8);
                pen.line(&[[15.5, 9.0], [21.5, 15.0]]);
                pen.line(&[[21.5, 9.0], [15.5, 15.0]]);
            }
            Self::Close => {
                pen.line(&[[5.5, 5.5], [18.5, 18.5]]);
                pen.line(&[[18.5, 5.5], [5.5, 18.5]]);
            }
            Self::Back => pen.line(&[[15.0, 4.5], [7.5, 12.0], [15.0, 19.5]]),
            Self::More => {
                for x in [5.5, 12.0, 18.5] {
                    pen.dot([x, 12.0], 1.5);
                }
            }
            Self::Grip => {
                pen.line(&[[0.5, 3.0], [23.5, 3.0]]);
                for y in [9.0, 15.0, 21.0] {
                    faint.line(&[[0.5, y], [23.5, y]]);
                }
            }
            Self::Download => {
                pen.line(&[[12.0, 3.0], [12.0, 15.0]]);
                pen.line(&[[7.0, 10.3], [12.0, 15.3], [17.0, 10.3]]);
                pen.line(&[[3.5, 15.5], [3.5, 20.5], [20.5, 20.5], [20.5, 15.5]]);
            }
            Self::Lyrics => {
                for (y, half) in [(5.0, 6.0), (9.7, 9.0), (14.4, 7.0), (19.1, 4.0)] {
                    let pen = if y == 9.7 { &pen } else { &faint };
                    pen.line(&[[12.0 - half, y], [12.0 + half, y]]);
                }
            }
            Self::Add => {
                pen.line(&[[12.0, 4.0], [12.0, 20.0]]);
                pen.line(&[[4.0, 12.0], [20.0, 12.0]]);
            }
            Self::Check => pen.line(&[[4.5, 12.5], [9.8, 17.8], [19.5, 6.5]]),
            Self::Warning => {
                pen.closed(&[[12.0, 3.0], [22.0, 20.5], [2.0, 20.5]], 1.6);
                pen.line(&[[12.0, 9.5], [12.0, 14.5]]);
                pen.dot([12.0, 17.3], 0.9);
            }
            Self::Grid => {
                for (x, y) in [(3.5, 3.5), (13.5, 3.5), (3.5, 13.5), (13.5, 13.5)] {
                    pen.rounded_rect([x, y], [x + 7.0, y + 7.0], 1.0);
                }
            }
            Self::MiniPlayer => {
                pen.rounded_rect([2.5, 4.5], [21.5, 19.5], 1.6);
                pen.fill(
                    &[[12.0, 11.5], [19.0, 11.5], [19.0, 17.0], [12.0, 17.0]],
                    0.6,
                );
            }
        }
    }

    /// The solid form that the docked player and the mini player use; other icons keep their outline.
    pub fn paint_filled(self, painter: &Painter, rect: Rect, color: Color32) {
        let pen = Pen::new(painter, rect, color);
        match self {
            Self::Play => pen.fill(&PLAY, 0.8),
            Self::Pause => {
                pen.fill(&[[5.5, 4.0], [10.0, 4.0], [10.0, 20.0], [5.5, 20.0]], 0.8);
                pen.fill(&[[14.0, 4.0], [18.5, 4.0], [18.5, 20.0], [14.0, 20.0]], 0.8);
            }
            Self::Next => {
                let faint = pen.with_color(color.gamma_multiply(0.6));
                faint.fill(&[[3.5, 4.0], [16.5, 12.0], [3.5, 20.0]], 0.8);
                pen.fill(&[[16.0, 3.8], [20.5, 3.8], [20.5, 20.2], [16.0, 20.2]], 2.2);
            }
            Self::Note => {
                let center = pen.at([8.2, 18.6]);
                let radius = Vec2::new(3.9, 3.0) * pen.scale;
                painter.add(Shape::ellipse_filled(center, radius, color));
                pen.fill(&[[10.6, 2.5], [12.1, 2.5], [12.1, 18.6], [10.6, 18.6]], 0.3);
                let outer = curve([[11.4, 2.5], [12.0, 7.0], [19.5, 8.0], [16.2, 14.6]]);
                let inner = curve([[11.4, 7.0], [13.5, 8.8], [17.8, 9.5], [15.4, 14.4]]);
                // A strip between the two curves: the flag as a whole is not convex.
                let mut flag = Mesh::default();
                for point in outer.iter().zip(&inner).flat_map(|(a, b)| [*a, *b]) {
                    flag.colored_vertex(pen.at(point), color);
                }
                for i in 0..flag.vertices.len() as u32 - 2 {
                    flag.add_triangle(i, i + 1, i + 2);
                }
                painter.add(flag);
            }
            _ => self.paint(painter, rect, color),
        }
    }
}

type Point = [f32; 2];

const PLAY: [Point; 3] = [[7.0, 4.0], [19.5, 12.0], [7.0, 20.0]];
const NEXT: [Point; 3] = [[6.0, 5.5], [15.5, 12.0], [6.0, 18.5]];
const SPEAKER: [Point; 6] = [
    [2.5, 9.2],
    [6.5, 9.2],
    [11.5, 4.8],
    [11.5, 19.2],
    [6.5, 14.8],
    [2.5, 14.8],
];

fn polar([x, y]: Point, radius: f32, angle: f32) -> Point {
    [x + radius * angle.cos(), y + radius * angle.sin()]
}

fn arc(center: Point, radius: f32, from: f32, to: f32) -> Vec<Point> {
    (0..=16)
        .map(|i| polar(center, radius, from + (to - from) * i as f32 / 16.0))
        .collect()
}

fn curve(points: [Point; 4]) -> Vec<Point> {
    let points = points.map(Pos2::from);
    let curve =
        CubicBezierShape::from_points_stroke(points, false, Color32::TRANSPARENT, Stroke::NONE);
    (0..=20)
        .map(|i| curve.sample(i as f32 / 20.0).into())
        .collect()
}

struct Pen<'a> {
    painter: &'a Painter,
    origin: Pos2,
    scale: f32,
    stroke: Stroke,
}

impl<'a> Pen<'a> {
    fn new(painter: &'a Painter, rect: Rect, color: Color32) -> Self {
        let size = rect.size().min_elem();
        Self {
            painter,
            origin: rect.center() - Vec2::splat(size / 2.0),
            scale: size / 24.0,
            stroke: Stroke::new((size / 21.0).max(1.15), color),
        }
    }

    fn with_color(&self, color: Color32) -> Self {
        Self {
            stroke: Stroke::new(self.stroke.width, color),
            ..*self
        }
    }

    fn at(&self, [x, y]: Point) -> Pos2 {
        self.origin + Vec2::new(x, y) * self.scale
    }

    fn line(&self, points: &[Point]) {
        let points = points.iter().map(|p| self.at(*p)).collect();
        self.painter.line(points, self.stroke);
    }

    fn curve(&self, points: [Point; 4]) {
        self.line(&curve(points));
    }

    fn circle(&self, center: Point, radius: f32) {
        self.painter
            .circle_stroke(self.at(center), radius * self.scale, self.stroke);
    }

    fn dot(&self, center: Point, radius: f32) {
        self.painter
            .circle_filled(self.at(center), radius * self.scale, self.stroke.color);
    }

    fn rounded_rect(&self, [left, top]: Point, [right, bottom]: Point, radius: f32) {
        let corners = [[left, top], [right, top], [right, bottom], [left, bottom]];
        self.closed(&corners, radius);
    }

    fn closed(&self, points: &[Point], radius: f32) {
        self.painter.add(Shape::closed_line(
            self.rounded(points, radius),
            self.stroke,
        ));
    }

    fn fill(&self, points: &[Point], radius: f32) {
        self.painter.add(Shape::convex_polygon(
            self.rounded(points, radius),
            self.stroke.color,
            Stroke::NONE,
        ));
    }

    /// The polygon with each corner cut by a quadratic curve that starts `radius` before it.
    fn rounded(&self, points: &[Point], radius: f32) -> Vec<Pos2> {
        let points: Vec<_> = points.iter().map(|p| self.at(*p)).collect();
        let radius = radius * self.scale;
        let count = points.len();
        (0..count)
            .flat_map(|i| {
                let corner = points[i];
                let towards = |other: Pos2| {
                    let side = other - corner;
                    corner + side.normalized() * radius.min(side.length() / 2.0)
                };
                let from = towards(points[(i + count - 1) % count]);
                let to = towards(points[(i + 1) % count]);
                (0..=4).map(move |step| {
                    let t = step as f32 / 4.0;
                    from.lerp(corner, t).lerp(corner.lerp(to, t), t)
                })
            })
            .collect()
    }
}
