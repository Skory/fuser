//! The tasks of a ring thread: futures of methods that waited, polled again on the thread
//! whose ring read their request, so that a method that waits answers without a hop to
//! another thread and back.
//!
//! A task's waker queues the task's id in its ring's woken list (`Ring::wake_task`). A wake
//! from another thread writes the ring's eventfd too when the list was empty, as a foreign
//! commit does. A wake on the ring thread needs none, as the thread checks the list before it
//! waits. The ring thread polls the woken tasks at the top of each pass of its loop, and hands
//! the tasks that it still has to [`RingTask::evict`] once it stops serving, so that a task
//! outlives its ring thread instead of being dropped with it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;

use crate::uring::ring::Ring;

/// A future that a ring thread runs, and that runs on elsewhere once the ring stops
pub(crate) trait RingTask: Future<Output = ()> + Send {
    /// Runs the task on another thread: its ring thread polls it no more
    fn evict(self: Pin<Box<Self>>);
}

pub(crate) type Task = Pin<Box<dyn RingTask>>;

/// Names a task of a ring thread. Never reused, so a wake that comes after its task ended
/// finds nothing
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TaskId(u64);

thread_local! {
    /// The tasks of the ring that this thread serves; `None` on any other thread
    static TASKS: RefCell<Option<Tasks>> = const { RefCell::new(None) };
}

struct Tasks {
    ring: Weak<Ring>,
    tasks: HashMap<TaskId, Entry>,
    next_id: u64,
}

struct Entry {
    task: Task,
    waker: Waker,
    wake: Arc<TaskWaker>,
}

/// Wakes one task of a ring. It holds the ring weakly: a task's future may keep its waker, and
/// the ring holds the task
struct TaskWaker {
    id: TaskId,
    ring: Weak<Ring>,
    /// Whether the id is in the ring's woken list, where it goes once per poll of the task
    queued: AtomicBool,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.queued.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ring) = self.ring.upgrade() {
            ring.wake_task(self.id);
        }
    }
}

/// Runs `task` on the ring that this thread serves: it is polled in the ring's next pass, and
/// then whenever it is woken. On a thread that serves no ring, `task` is given back
#[cfg_attr(
    not(any(feature = "tokio", test)),
    expect(dead_code, reason = "only the tokio executor spawns ring tasks")
)]
pub(crate) fn spawn(task: Task) -> Result<(), Task> {
    TASKS.with(|tasks| {
        let mut tasks = tasks.borrow_mut();
        let Some(tasks) = tasks.as_mut() else {
            return Err(task);
        };
        let id = TaskId(tasks.next_id);
        tasks.next_id += 1;
        let wake = Arc::new(TaskWaker {
            id,
            ring: tasks.ring.clone(),
            queued: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&wake));
        // On the ring thread, so this queues the task without a write of the eventfd
        waker.wake_by_ref();
        tasks.tasks.insert(id, Entry { task, waker, wake });
        Ok(())
    })
}

/// Hands every task of the ring that this thread serves to [`RingTask::evict`], as before the
/// thread blocks on something that its tasks may be needed for
pub(crate) fn evict_all() {
    let evicted: Vec<Entry> = TASKS.with(|tasks| {
        tasks
            .borrow_mut()
            .as_mut()
            .map(|tasks| tasks.tasks.drain().map(|(_, entry)| entry).collect())
            .unwrap_or_default()
    });
    for entry in evicted {
        entry.task.evict();
    }
}

/// Polls each task of `ring` that was woken since the last call, once. Called by the thread
/// that serves `ring`. A task woken again meanwhile is in `ring`'s woken list for the next call
pub(super) fn run_woken(ring: &Ring) {
    for id in ring.take_woken() {
        let entry = TASKS.with(|tasks| tasks.borrow_mut().as_mut()?.tasks.remove(&id));
        let Some(mut entry) = entry else {
            continue;
        };
        // Before the poll, so that a wake during it queues the task again
        entry.wake.queued.store(false, Ordering::Release);
        let mut cx = Context::from_waker(&entry.waker);
        // The task is out of the table while it is polled, which may spawn or evict
        match catch_unwind(AssertUnwindSafe(|| entry.task.as_mut().poll(&mut cx))) {
            Ok(Poll::Pending) => TASKS.with(|tasks| {
                if let Some(tasks) = tasks.borrow_mut().as_mut() {
                    tasks.tasks.insert(id, entry);
                }
            }),
            Ok(Poll::Ready(())) => {}
            // As a task of a runtime that panics: dropped, so that its reply is EIO
            Err(_) => {
                let _ = catch_unwind(AssertUnwindSafe(|| drop(entry)));
            }
        }
    }
}

/// Makes this thread run the tasks of a ring until dropped, when the tasks left are evicted
pub(super) struct Serving(());

impl Serving {
    pub(super) fn new(ring: &Arc<Ring>) -> Self {
        TASKS.with(|tasks| {
            *tasks.borrow_mut() = Some(Tasks {
                ring: Arc::downgrade(ring),
                tasks: HashMap::new(),
                next_id: 0,
            });
        });
        Self(())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        evict_all();
        TASKS.with(|tasks| *tasks.borrow_mut() = None);
    }
}
