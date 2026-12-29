//! How panes share the screen.

/// Part of the screen, in cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Area {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}
impl Area {
    pub fn contains(self, x: u16, y: u16) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// One next to the other.
    Beside,
    /// One above the other.
    Below,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Pane(u32),
    Group(Split, Vec<Node>),
}
impl Node {
    pub fn panes(&self) -> Vec<u32> {
        match self {
            Self::Pane(id) => vec![*id],
            Self::Group(_, all) => all.iter().flat_map(Self::panes).collect(),
        }
    }
    /// Puts a new pane next to `at`. Panes in one direction get equal shares.
    pub fn split(&mut self, at: u32, new: u32, how: Split) {
        match self {
            Self::Pane(id) if *id == at => {
                *self = Self::Group(how, vec![Self::Pane(at), Self::Pane(new)]);
            }
            Self::Pane(_) => {}
            Self::Group(direction, all) => {
                let here = all.iter().position(|n| *n == Self::Pane(at));
                match here.filter(|_| *direction == how) {
                    Some(n) => all.insert(n + 1, Self::Pane(new)),
                    None => all.iter_mut().for_each(|n| n.split(at, new, how)),
                }
            }
        }
    }
    /// Shows another agent in a pane.
    pub fn replace(&mut self, old: u32, new: u32) {
        match self {
            Self::Pane(id) if *id == old => *id = new,
            Self::Pane(_) => {}
            Self::Group(_, all) => all.iter_mut().for_each(|n| n.replace(old, new)),
        }
    }
    /// Removes a pane, unless it is the only one.
    pub fn remove(&mut self, id: u32) {
        let Self::Group(_, all) = self else { return };
        all.retain(|n| *n != Self::Pane(id));
        all.iter_mut().for_each(|n| n.remove(id));
        if all.len() == 1 {
            *self = all.remove(0);
        }
    }
    /// The area of every pane. One column or row stays free between neighbours.
    pub fn arrange(&self, area: Area) -> Vec<(u32, Area)> {
        let mut out = vec![];
        self.place(area, &mut out);
        out
    }
    fn place(&self, area: Area, out: &mut Vec<(u32, Area)>) {
        let (how, all) = match self {
            Self::Pane(id) => return out.push((*id, area)),
            Self::Group(how, all) => (*how, all),
        };
        let count = all.len() as u16;
        const GAP: u16 = 1;
        let whole = match how {
            Split::Beside => area.width,
            Split::Below => area.height,
        }
        .saturating_sub(GAP * (count - 1));
        let mut at = 0;
        for (n, node) in all.iter().enumerate() {
            let size = whole / count + u16::from((n as u16) < whole % count);
            let part = match how {
                Split::Beside => Area {
                    x: area.x + at,
                    width: size,
                    ..area
                },
                Split::Below => Area {
                    y: area.y + at,
                    height: size,
                    ..area
                },
            };
            node.place(part, out);
            at += size + GAP;
        }
    }
}
/// The closest pane in a direction, `(-1, 0)` for the left.
pub fn neighbour(all: &[(u32, Area)], from: u32, (dx, dy): (i32, i32)) -> Option<u32> {
    let middle = |a: &Area| {
        (
            i32::from(a.x) * 2 + i32::from(a.width),
            i32::from(a.y) * 2 + i32::from(a.height),
        )
    };
    let (x, y) = middle(&all.iter().find(|(id, _)| *id == from)?.1);
    all.iter()
        .filter(|(id, _)| *id != from)
        .filter_map(|(id, a)| {
            let (ox, oy) = middle(a);
            let ahead = (ox - x) * dx + (oy - y) * dy;
            let aside = ((ox - x) * dy).abs() + ((oy - y) * dx).abs();
            (ahead > 0).then_some((ahead + 2 * aside, *id))
        })
        .min()
        .map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    const SCREEN: Area = Area {
        x: 0,
        y: 0,
        width: 121,
        height: 40,
    };
    #[test]
    fn panes_fill_the_screen_and_come_back() {
        let mut n = Node::Pane(1);
        n.split(1, 2, Split::Beside);
        let two = n.arrange(SCREEN);
        assert_eq!((two[0].1.width, two[1].1.x, two[1].1.width), (60, 61, 60));
        n.split(2, 3, Split::Beside);
        assert_eq!(n.panes(), [1, 2, 3]);
        let widths: Vec<_> = n.arrange(SCREEN).iter().map(|(_, a)| a.width).collect();
        assert_eq!(widths, [40, 40, 39]);
        n.remove(3);
        n.split(2, 4, Split::Below);
        let all = n.arrange(SCREEN);
        assert_eq!(
            all[2].1,
            Area {
                x: 61,
                y: 21,
                width: 60,
                height: 19
            }
        );
        assert_eq!(neighbour(&all, 1, (1, 0)), Some(2));
        assert_eq!(neighbour(&all, 2, (0, 1)), Some(4));
        assert_eq!(neighbour(&all, 4, (-1, 0)), Some(1));
        assert_eq!(neighbour(&all, 1, (-1, 0)), None);
        n.remove(4);
        n.remove(1);
        assert_eq!(n, Node::Pane(2));
        n.remove(2);
        assert_eq!(n, Node::Pane(2));
    }
    #[test]
    fn a_tiny_screen_is_no_problem() {
        let mut n = Node::Pane(1);
        n.split(1, 2, Split::Beside);
        n.split(1, 3, Split::Below);
        for size in 0..4 {
            let area = Area {
                width: size,
                height: size,
                ..SCREEN
            };
            assert_eq!(n.arrange(area).len(), 3);
        }
    }
}
