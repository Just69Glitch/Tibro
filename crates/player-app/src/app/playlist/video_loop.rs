//! How often the open video plays before the player goes on.
use player_state::OpenTarget;

/// Beyond what can be typed.
const MOST: i32 = 999;

/// It belongs to one video and is not kept.
#[derive(Default)]
pub(in crate::app) struct VideoLoop {
    video: Option<OpenTarget>,
    plays: Plays,
}
#[derive(Clone, Copy, Default, PartialEq)]
enum Plays {
    #[default]
    Once,
    /// The one that runs counts too.
    Times {
        all: i32,
        left: i32,
    },
    Forever,
}

impl VideoLoop {
    /// Another video starts without a loop.
    pub(super) fn belongs_to(&mut self, video: Option<&OpenTarget>) {
        if self.video.as_ref() != video {
            self.video = video.cloned();
            self.plays = Plays::Once;
        }
    }
    /// How often in all: 1 is no loop, 0 has no end.
    pub(in crate::app) fn choose(&mut self, all: i32) {
        self.plays = match all {
            0 => Plays::Forever,
            2.. => {
                let all = all.min(MOST);
                Plays::Times { all, left: all }
            }
            _ => Plays::Once,
        };
    }
    /// Whether the end of the video leads back to its start.
    pub(in crate::app) fn again(&self) -> bool {
        match self.plays {
            Plays::Once => false,
            Plays::Times { left, .. } => left > 1,
            Plays::Forever => true,
        }
    }
    pub(super) fn count_end(&mut self) {
        if let Plays::Times { left, .. } = &mut self.plays {
            *left -= 1;
            if *left < 1 {
                self.plays = Plays::Once;
            }
        }
    }
    /// What was chosen and how many plays are left, in the numbers of `choose`.
    pub(in crate::app) fn numbers(&self) -> (i32, i32) {
        match self.plays {
            Plays::Once => (1, 1),
            Plays::Times { all, left } => (all, left),
            Plays::Forever => (0, 0),
        }
    }
}
