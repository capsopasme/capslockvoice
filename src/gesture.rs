//! CapsLock 长按/短按状态机。纯逻辑：输入事件，输出“要不要吞掉这个键”和动作列表。
//!
//! 设计要点：
//! - 按下即开始录音（避免吞掉第一个字），短按则丢弃录音并补发一次 CapsLock。
//! - 长按阈值之前按了别的键（快速打字时的连击重叠），立即按短按处理，
//!   并让 CapsLock 排在那个键之前生效。

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    /// CapsLock 按住中，还没到长按阈值。
    Pending,
    /// 长按成立，松开即上屏。
    Recording,
    /// 这次按压已经处理完了，只等物理松开。
    Consumed,
    /// 带修饰键的 CapsLock，原样放行。
    PassThrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    CapsDown {
        modified: bool,
    },
    CapsUp,
    OtherKeyDown,
    /// 当前定时器到点：Pending 时是长按阈值，Recording 时是最长录音时间。
    Timer,
    /// 锁屏、休眠、切到管理员窗口等：之后很可能收不到松开事件。
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    StartCapture,
    FinishCapture,
    CancelCapture,
    ArmHoldTimer,
    ArmMaxTimer,
    DisarmTimer,
    ShowRecording,
    ToggleCapsLock,
    /// 把当前这个（被吞掉的）按键在 CapsLock 之后重新发出去。
    ReplayKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub swallow: bool,
    pub actions: &'static [Action],
}

#[derive(Debug)]
pub struct Gesture {
    state: State,
}

impl Default for Gesture {
    fn default() -> Self {
        Self::new()
    }
}

impl Gesture {
    pub const fn new() -> Self {
        Self { state: State::Idle }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn on(&mut self, event: Event) -> Outcome {
        use Action::*;
        use Event as E;
        use State as S;

        let (next, swallow, actions): (State, bool, &'static [Action]) = match (self.state, event) {
            (S::Idle, E::CapsDown { modified: false }) => {
                (S::Pending, true, &[StartCapture, ArmHoldTimer])
            }
            (S::Idle, E::CapsDown { modified: true }) => (S::PassThrough, false, &[]),
            // 系统的按键连发
            (s @ (S::Pending | S::Recording | S::Consumed), E::CapsDown { .. }) => (s, true, &[]),
            (S::PassThrough, E::CapsDown { .. }) => (S::PassThrough, false, &[]),

            (S::Pending, E::CapsUp) => {
                (S::Idle, true, &[DisarmTimer, CancelCapture, ToggleCapsLock])
            }
            (S::Recording, E::CapsUp) => (S::Idle, true, &[DisarmTimer, FinishCapture]),
            (S::Consumed, E::CapsUp) => (S::Idle, true, &[]),
            (S::Idle | S::PassThrough, E::CapsUp) => (S::Idle, false, &[]),

            (S::Pending, E::OtherKeyDown) => (
                S::Consumed,
                true,
                &[DisarmTimer, CancelCapture, ToggleCapsLock, ReplayKey],
            ),
            (s, E::OtherKeyDown) => (s, false, &[]),

            (S::Pending, E::Timer) => (S::Recording, false, &[ArmMaxTimer, ShowRecording]),
            // 录满上限：直接上屏，之后忽略这次按压
            (S::Recording, E::Timer) => (S::Consumed, false, &[DisarmTimer, FinishCapture]),
            (s, E::Timer) => (s, false, &[DisarmTimer]),

            (S::Pending | S::Recording, E::Reset) => {
                (S::Idle, false, &[DisarmTimer, CancelCapture])
            }
            (_, E::Reset) => (S::Idle, false, &[]),
        };
        self.state = next;
        Outcome { swallow, actions }
    }
}

#[cfg(test)]
mod tests {
    use super::Action::*;
    use super::Event as E;
    use super::*;

    const DOWN: Event = E::CapsDown { modified: false };

    fn run(g: &mut Gesture, events: &[Event]) -> Vec<Action> {
        events
            .iter()
            .flat_map(|e| g.on(*e).actions.to_vec())
            .collect()
    }

    #[test]
    fn tap_toggles_capslock_and_drops_audio() {
        let mut g = Gesture::new();
        assert_eq!(
            run(&mut g, &[DOWN, E::CapsUp]),
            [
                StartCapture,
                ArmHoldTimer,
                DisarmTimer,
                CancelCapture,
                ToggleCapsLock
            ]
        );
        assert_eq!(g.state(), State::Idle);
    }

    #[test]
    fn hold_commits_on_release_even_with_autorepeat() {
        let mut g = Gesture::new();
        let a = run(&mut g, &[DOWN, DOWN, E::Timer, DOWN, DOWN, E::CapsUp]);
        assert_eq!(
            a,
            [
                StartCapture,
                ArmHoldTimer,
                ArmMaxTimer,
                ShowRecording,
                DisarmTimer,
                FinishCapture
            ]
        );
        assert_eq!(g.state(), State::Idle);
    }

    #[test]
    fn rollover_typing_toggles_before_the_next_key() {
        let mut g = Gesture::new();
        g.on(DOWN);
        let o = g.on(E::OtherKeyDown);
        assert!(o.swallow);
        assert_eq!(
            o.actions,
            [DisarmTimer, CancelCapture, ToggleCapsLock, ReplayKey]
        );
        // 之后的按键照常放行，CapsLock 松开不再二次切换
        assert!(!g.on(E::OtherKeyDown).swallow);
        let up = g.on(E::CapsUp);
        assert!(up.swallow && up.actions.is_empty());
        assert_eq!(g.state(), State::Idle);
    }

    #[test]
    fn keys_while_recording_pass_through() {
        let mut g = Gesture::new();
        run(&mut g, &[DOWN, E::Timer]);
        let o = g.on(E::OtherKeyDown);
        assert!(!o.swallow && o.actions.is_empty());
        assert_eq!(g.state(), State::Recording);
    }

    #[test]
    fn modified_capslock_is_untouched() {
        let mut g = Gesture::new();
        for e in [E::CapsDown { modified: true }, DOWN, E::CapsUp] {
            let o = g.on(e);
            assert!(!o.swallow && o.actions.is_empty(), "{e:?}");
        }
        assert_eq!(g.state(), State::Idle);
    }

    #[test]
    fn unseen_key_up_passes() {
        let mut g = Gesture::new();
        assert!(!g.on(E::CapsUp).swallow);
    }

    #[test]
    fn max_duration_commits_once() {
        let mut g = Gesture::new();
        let a = run(&mut g, &[DOWN, E::Timer, E::Timer, E::CapsUp]);
        assert_eq!(a.iter().filter(|x| **x == FinishCapture).count(), 1);
        assert_eq!(g.state(), State::Idle);
    }

    #[test]
    fn lost_key_up_after_max_duration_recovers() {
        let mut g = Gesture::new();
        run(&mut g, &[DOWN, E::Timer, E::Timer]);
        // 松开事件丢了：下一次按压被忽略，再下一次恢复正常
        run(&mut g, &[DOWN, E::CapsUp]);
        assert_eq!(run(&mut g, &[DOWN]), [StartCapture, ArmHoldTimer]);
    }

    #[test]
    fn reset_cancels_capture() {
        for prefix in [&[DOWN][..], &[DOWN, E::Timer][..]] {
            let mut g = Gesture::new();
            run(&mut g, prefix);
            assert_eq!(g.on(E::Reset).actions, [DisarmTimer, CancelCapture]);
            assert_eq!(g.state(), State::Idle);
        }
    }

    #[test]
    fn every_started_capture_is_ended_exactly_once() {
        // 穷举所有长度 7 以内的事件序列：录音开始和结束必须严格成对。
        let alphabet = [
            DOWN,
            E::CapsDown { modified: true },
            E::CapsUp,
            E::OtherKeyDown,
            E::Timer,
            E::Reset,
        ];
        let mut n = 0u32;
        for len in 1..=7u32 {
            for mut code in 0..alphabet.len().pow(len) {
                let mut g = Gesture::new();
                let mut capturing = false;
                for _ in 0..len {
                    let e = alphabet[code % alphabet.len()];
                    code /= alphabet.len();
                    for a in g.on(e).actions {
                        match a {
                            StartCapture => {
                                assert!(!capturing);
                                capturing = true;
                            }
                            FinishCapture | CancelCapture => {
                                assert!(capturing);
                                capturing = false;
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(
                        capturing,
                        matches!(g.state(), State::Pending | State::Recording)
                    );
                }
                n += 1;
            }
        }
        assert!(n > 300_000);
    }
}
