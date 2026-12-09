use std::path::PathBuf;

#[allow(dead_code)]
pub enum FsEvent {
    Created(PathBuf),
    Deleted(PathBuf),
    Renamed { from: PathBuf, to: PathBuf },
    Modified(PathBuf),
    Dirty(PathBuf),
    NeedFullRescan,
}
