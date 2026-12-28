//! Where a read head that goes round a loop is after any number of frames, without following it there.

/// A loop as a read head goes round it, in units of which its edges and the head's places and
/// steps are whole numbers.
pub struct Rounds {
    /// The loop's edges, its end exclusive.
    pub edges: (i128, i128),
    /// How much of its end crosses over into its start.
    pub cross: i128,
    pub bounce: bool,
    /// The places the head plays, its end exclusive: anywhere else its voice ends.
    pub span: (i128, i128),
    /// A frame of the source.
    pub frame: i128,
}

/// A head's place and its step to the next.
type Head = (i128, i128);

/// What happens to a head that comes to some places of the loop.
#[derive(Clone, Copy)]
enum Event {
    /// It is kept off the loop's end, and goes on from here.
    Kept(Head),
    Ended,
}

impl Rounds {
    /// Takes a head past an edge of the loop to where the loop goes on.
    fn go_round(&self, (pos, step): Head) -> Head {
        let ((a, b), over) = (self.edges, step > 0);
        let (pos, step) = match self.bounce {
            true => (2 * (if over { b } else { a }) - pos, -step),
            false => (if over { pos - self.around() } else { pos + self.around() }, step),
        };
        (pos.min(b - self.frame).max(a), step)
    }

    /// How far a head goes in a round, one way.
    fn around(&self) -> i128 {
        self.edges.1 - self.edges.0 - self.cross
    }

    fn plays(&self, pos: i128) -> bool {
        (self.span.0..self.span.1).contains(&pos)
    }

    /// Where `head` is `frames` later; `None` where its voice has ended by then.
    pub fn after(&self, (pos, step): Head, frames: i128) -> Option<Head> {
        let (a, b) = self.edges;
        let to_edge = if step > 0 { (b - pos + step - 1).div_euclid(step) } else { (pos - a).div_euclid(-step) + 1 };
        let straight = frames.min(to_edge.max(0));
        if straight > 0 && !(self.plays(pos) && self.plays(pos + (straight - 1) * step)) {
            return None;
        }
        let head = (pos + straight * step, step);
        if frames < to_edge {
            return Some(head);
        }
        let (head, left) = (self.go_round(head), frames - straight);
        if step.abs() < self.around() { self.after_rounds(head, left) } else { self.after_leaps(head, left) }
    }

    /// The same for a head that steps less than a round, from inside the loop. It moves along a
    /// circle until it is kept off the loop's end; from there on it does the same again and again.
    fn after_rounds(&self, mut head: Head, mut left: i128) -> Option<Head> {
        let circle = if self.bounce { 2 * self.around() } else { self.around() };
        let pace = if self.bounce { head.1.abs() } else { head.1 }.rem_euclid(circle);
        let events = self.events(head.1);
        let mut kept = [None; 2];
        while left > 0 {
            if !self.plays(head.0) {
                return None;
            }
            let place = self.place(head);
            let first = |&((from, to), event): &((i128, i128), Event)| {
                let from_next = |at: i128| at.min(circle - 1) - place - pace;
                let frames = (from <= to).then(|| first_within(pace, circle, (from_next(from), from_next(to))))??;
                Some((frames + 1, event))
            };
            match events.iter().filter_map(first).min_by_key(|(frames, _)| *frames) {
                Some((frames, Event::Ended)) if frames < left => return None,
                Some((frames, Event::Kept(from))) if frames <= left => {
                    (head, left) = (from, left - frames);
                    let before = &mut kept[usize::from(from.1 > 0)];
                    match *before {
                        Some(before) => {
                            left %= before - left;
                            kept = [None; 2];
                        }
                        None => *before = Some(left),
                    }
                }
                _ => return Some(self.head_at((place + left * pace).rem_euclid(circle), head.1)),
            }
        }
        Some(head)
    }

    /// Where a head is on the circle its rounds go along: there and back again for a loop that bounces.
    fn place(&self, (pos, step): Head) -> i128 {
        let from_start = pos - self.edges.0;
        match self.bounce {
            true if step > 0 => from_start,
            true => (2 * self.around() - from_start) % (2 * self.around()),
            false => pos - self.circle_start(step),
        }
    }

    /// The head at a `place` of that circle, `step` being its step at some other.
    fn head_at(&self, place: i128, step: i128) -> Head {
        let (a, width) = (self.edges.0, self.around());
        match self.bounce {
            true if place > 0 && place < width => (a + place, step.abs()),
            true => (a + (2 * width - place) % (2 * width), -step.abs()),
            false => (self.circle_start(step) + place, step),
        }
    }

    /// Where a loop that wraps starts, played with `step`: past what has crossed over.
    fn circle_start(&self, step: i128) -> i128 {
        self.edges.0 + if step > 0 { self.cross } else { 0 }
    }

    /// The places of the circle, first and last, where something happens to a head that comes there
    /// with `step`.
    fn events(&self, step: i128) -> [((i128, i128), Event); 5] {
        let ((_, b), (low, high)) = (self.edges, self.span);
        let (around, last, pace) = (self.around(), b - self.frame, step.abs());
        if self.bounce {
            let (low, high) = (low - self.edges.0, high - self.edges.0);
            return [
                ((around, around + self.frame - 1), Event::Kept((last, -pace))),
                ((around - self.frame + 1, pace), Event::Kept((last, pace))),
                ((0, low - 1), Event::Ended),
                ((high.max(0), 2 * around - high.max(1)), Event::Ended),
                ((2 * around - low + 1, 2 * around - 1), Event::Ended),
            ];
        }
        let start = self.circle_start(step);
        // It comes from the other edge: no further than its step, forwards.
        let furthest = if step > 0 { step } else { around } - 1;
        let nothing = ((1, 0), Event::Ended);
        [
            ((last - start + 1, furthest), Event::Kept((last, step))),
            ((0, low - start - 1), Event::Ended),
            (((high - start).max(0), around - 1), Event::Ended),
            nothing,
            nothing,
        ]
    }

    /// The same for a head that steps a round or more. Two frames move it as far as the two before
    /// did, until it is held at an edge.
    fn after_leaps(&self, mut head: Head, mut left: i128) -> Option<Head> {
        if self.bounce && head.1 < 0 && left > 0 {
            (head, left) = (self.leap(head)?, left - 1);
        }
        let mut before = None;
        while left >= 2 {
            let from = head.0;
            (head, left) = (self.leap(self.leap(head)?)?, left - 2);
            let moved = head.0 - from;
            if before.replace(moved) == Some(moved) {
                let room = if moved > 0 { self.edges.1 - self.frame - head.0 } else { head.0 - self.edges.0 };
                let alike = room.checked_div(moved.abs()).unwrap_or(left).min(left / 2);
                let skipped = (alike - 1).max(0);
                (head.0, left) = (head.0 + skipped * moved, left - 2 * skipped);
            }
        }
        if left > 0 { self.leap(head) } else { Some(head) }
    }

    /// The head a frame later, `None` where its voice has ended.
    fn leap(&self, (pos, step): Head) -> Option<Head> {
        let (a, b) = self.edges;
        let on = (pos + step, step);
        let past = if step > 0 { on.0 >= b } else { on.0 < a };
        self.plays(pos).then(|| if past { self.go_round(on) } else { on })
    }
}

/// The first multiple of `pace` that lies between `from` and `to` on a circle `around` long.
fn first_within(pace: i128, around: i128, (from, to): (i128, i128)) -> Option<i128> {
    let (from, to) = (from.rem_euclid(around), to.rem_euclid(around));
    if from == 0 || from > to {
        return Some(0);
    }
    if pace == 0 {
        return None;
    }
    let first = (from + pace - 1) / pace;
    if first * pace <= to {
        return Some(first);
    }
    // None in the first round: the rounds move along the pace as the pace does along the circle.
    let rounds = first_within(around % pace, pace, (-to, -from))?;
    Some((from + around * rounds + pace - 1) / pace)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The head `frames` later, followed frame by frame.
    fn followed(rounds: &Rounds, head: Head, frames: i128) -> Option<Head> {
        (0..frames).try_fold(head, |head, _| rounds.leap(head))
    }

    /// Every small loop, start and speed there is, against the head followed frame by frame.
    #[test]
    fn a_head_skipped_ahead_is_where_it_would_have_gone() {
        for (frame, width, cross) in (1..=4).flat_map(|frame| (2 * frame..=13).flat_map(move |width| (0..=width / 2).map(move |cross| (frame, width, cross)))) {
            for bounce in [false, true].into_iter().filter(|bounce| !bounce || cross == 0) {
                for (low, high) in [(-3, 0), (2, 0), (-3, -2), (1, -1)] {
                    let rounds = Rounds { edges: (0, width), cross, bounce, span: (low, width + high), frame };
                    for step in (-width - 6..=width + 6).filter(|step| *step != 0) {
                        for start in if step > 0 { 0..width } else { 1..width + 3 } {
                            for frames in [0, 1, 2, 3, 5, 8, 13, 26, 27, 64, 101] {
                                let what = format!(
                                    "frame {frame}, width {width}, cross {cross}, bounce {bounce}, span {low} {high}, from {start} by {step}, {frames} frames"
                                );
                                assert_eq!(rounds.after((start, step), frames), followed(&rounds, (start, step), frames), "{what}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Far beyond what could be followed, in one go and in two.
    #[test]
    fn a_head_skipped_ahead_twice_is_where_the_whole_way_takes_it() {
        const FRAME: i128 = 1 << 20;
        for (width, cross, bounce) in [(1500 * FRAME, 0, true), (1500 * FRAME, 0, false), (77 * FRAME + 12_345, 9 * FRAME + 7, false), (3 * FRAME + 1, 0, true)]
        {
            let rounds = Rounds { edges: (FRAME, FRAME + width), cross, bounce, span: (0, FRAME + width), frame: FRAME };
            for step in [FRAME, FRAME / 3, 2 * FRAME, 5 * FRAME / 2 + 1, 70 * FRAME - 3].into_iter().flat_map(|step| [step, -step]) {
                let head = (2 * FRAME, step);
                for (first, then) in [(1_000_000_007, 1), (1_000_000_000_000_000, 999_999_999_989)] {
                    let on = rounds.after(head, first).and_then(|head| rounds.after(head, then));
                    assert!(
                        on.is_some() && on == rounds.after(head, first + then),
                        "{width} crossed by {cross}, bounce {bounce}, by {step}: {first} and {then} frames"
                    );
                }
            }
        }
    }
}
