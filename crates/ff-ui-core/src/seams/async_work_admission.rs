//! Saturation admission gate for unfinished async tasks (`AsyncWorkAdmission.h`).

pub trait AsyncTaskHandle {
    fn is_finished(&self) -> bool;
}

impl<T> AsyncTaskHandle for std::thread::JoinHandle<T> {
    fn is_finished(&self) -> bool {
        self.is_finished()
    }
}

pub fn admit_async_work<T: AsyncTaskHandle>(work: &mut Vec<T>, limit: usize) -> bool {
    work.retain(|item| !item.is_finished());
    work.len() < limit
}
