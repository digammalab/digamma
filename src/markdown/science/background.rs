//! One renderer, one bounded queue per UI thread. A response belongs to its
//! input, never to a row index that can already display a different note.
use super::{Key, PIXEL_LIMIT, Rendered, SciencePreview, prepare, problem, remember};
use slint::{Model, Timer, TimerMode, VecModel};
use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
    time::Duration,
};

const CAPACITY: usize = 8;
const STOPPED: &str = "Не удалось запустить предпросмотр. Перезапустите Digamma.";
const LOADING: &str = "Подготовка предпросмотра…";

struct Queue {
    requests: SyncSender<Key>,
    answers: Receiver<Rendered>,
    pending: VecDeque<(Key, VecModel<i32>)>,
    watchdog: Timer,
}

thread_local! {
    static QUEUE: RefCell<Option<Queue>> = const { RefCell::new(None) };
}

pub(in crate::markdown) fn enable_background() {
    QUEUE.with_borrow_mut(|slot| {
        slot.get_or_insert_with(|| {
            let (requests, jobs) = mpsc::sync_channel(CAPACITY);
            // Never pool a whole queue of high-resolution pictures in the event loop.
            let (ready, answers) = mpsc::sync_channel(1);
            let _ = thread::Builder::new()
                .name("digamma-science".into())
                .stack_size(12 * 1024 * 1024)
                .spawn(move || {
                    for key in jobs {
                        let output = prepare(&key).and_then(|parts| {
                            // An immediately evicted answer would keep scheduling itself.
                            if super::pixels(&parts) > PIXEL_LIMIT {
                                return Err("Слишком большое изображение для просмотра".into());
                            }
                            Ok(parts)
                        });
                        if ready.send(output).is_err() {
                            break;
                        }
                        if !cfg!(test) {
                            let _ = slint::invoke_from_event_loop(deliver);
                        }
                    }
                });
            Queue {
                requests,
                answers,
                pending: VecDeque::new(),
                watchdog: Timer::default(),
            }
        });
    });
}

pub(super) fn request(key: &Key) -> Option<SciencePreview> {
    QUEUE.with_borrow_mut(|slot| {
        let queue = slot.as_mut()?;
        let idx = if let Some(i) = queue.pending.iter().position(|(k, _)| k == key) {
            i
        } else if queue.pending.len() == CAPACITY {
            // Back pressure: the next completed job wakes these bindings to retry.
            0
        } else {
            if queue.requests.try_send(key.clone()).is_err() {
                return Some(problem(STOPPED));
            }
            if queue.pending.is_empty() && !cfg!(test) {
                // Also complete failed jobs if the worker exits or a wakeup is lost.
                queue
                    .watchdog
                    .start(TimerMode::Repeated, Duration::from_millis(250), deliver);
            }
            queue
                .pending
                .push_back((key.clone(), VecModel::from(vec![0])));
            queue.pending.len() - 1
        };
        queue.pending[idx]
            .1
            .model_tracker()
            .track_row_data_changes(0);
        Some(problem(LOADING))
    })
}

fn deliver() {
    // A single worker and FIFO channels preserve the association even on error.
    let response = QUEUE.with_borrow_mut(|slot| {
        let queue = slot.as_mut()?;
        let answer = match queue.answers.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(STOPPED.into()),
        };
        let (key, signal) = queue.pending.pop_front()?;
        if queue.pending.is_empty() && !cfg!(test) {
            queue.watchdog.stop();
        }
        Some((key, answer, signal))
    });
    if let Some((key, answer, signal)) = response {
        remember(key, answer);
        // Release all borrows first. Slint may immediately evaluate a binding.
        signal.set_row_data(0, 1);
    }
}
