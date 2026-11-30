//! 鸿蒙文件选择后端：实现 craft `Files` trait（v0.25.0 起文件选择从 `Services::pick_open/pick_save`
//! 迁移到 `Host::files`），把「打开 / 另存为 / 选文件夹」对接到 bridge 弹 ArkTS 系统选择器
//! （复用 v0.24.1 的 `open` / `download` 通道语义），文件读写走 OHOS 沙箱 `std::fs`。
//!
//! pick / save 是**异步**的：`pick` 立即返回 ticket（`PickId`），答案在后续帧经 `take_answer`
//! 到达。pick 时 spawn 一个后台线程同步阻塞等 bridge 回包（弹系统选择器、用户作答），完成后把
//! 结果写入共享 `answered` 表；主帧的 `take_answer` 命中即取走。这样系统选择器不卡渲染帧，且
//! 与 craft 的「pick 排队 → 后续 pass 取答案」语义完全一致。
#[cfg(target_env = "ohos")]
use crate::bridge;
#[cfg(target_env = "ohos")]
use craft::host::{
    FileError, Files, PickId, PickKind, PickRequest, Picked, PendingPick, WriteIntent,
};
#[cfg(target_env = "ohos")]
use std::collections::VecDeque;
#[cfg(target_env = "ohos")]
use std::path::{Path, PathBuf};
#[cfg(target_env = "ohos")]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

#[cfg(target_env = "ohos")]
struct Inner {
    next: AtomicU64,
    /// 已到达的答案：ticket → 用户的选择。`take_answer` 命中即移除。
    answered: Mutex<std::collections::HashMap<u64, Picked>>,
    /// 未完成（选择器还在屏幕上）的 pick，按到达顺序。队头是 `pending_pick`。
    pending: Mutex<VecDeque<(u64, PickRequest)>>,
    /// 每个 `purpose` 记住的上次选择目录，下次同 purpose 的 pick 从这里起步。
    last_folder: Mutex<std::collections::HashMap<String, PathBuf>>,
}

/// 鸿蒙 `Files` 后端。`Send + Sync`（craft 要求）：内部状态全部用 `Arc<Inner>` 共享。
#[cfg(target_env = "ohos")]
pub struct OhosFiles {
    /// OHOS 沙箱文件目录（write/read 的根）。
    #[allow(dead_code)]
    root: String,
    inner: Arc<Inner>,
}

#[cfg(target_env = "ohos")]
impl OhosFiles {
    pub fn new(root: &str) -> Self {
        Self {
            root: root.to_string(),
            inner: Arc::new(Inner {
                next: AtomicU64::new(0),
                answered: Mutex::new(std::collections::HashMap::new()),
                pending: Mutex::new(VecDeque::new()),
                last_folder: Mutex::new(std::collections::HashMap::new()),
            }),
        }
    }

    fn alloc_id(&self) -> PickId {
        PickId(self.inner.next.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// pick 的 kind → bridge 的 kind 字符串（ArkTS 侧据此弹对应的系统选择器）。
    fn bridge_kind(kind: PickKind) -> &'static str {
        match kind {
            PickKind::Open | PickKind::OpenMany => "open",
            PickKind::Save => "save",
            PickKind::Folder => "folder",
        }
    }
}

/// 把一次「弹系统选择器」放到后台线程：同步阻塞等 bridge 回包，把结果按 `PickKind` 映射为
/// `Picked`，写入共享 `answered` 表，并把 ticket 从 `pending` 移除。主帧不阻塞。
#[cfg(target_env = "ohos")]
fn run_picker(
    inner: &Arc<Inner>,
    id: PickId,
    request: PickRequest,
    kind: &'static str,
    suggested: String,
    bytes: Option<Vec<u8>>,
) {
    let result = match bridge::request(kind, &suggested, bytes.as_deref().unwrap_or(&[])) {
        Ok((path, _data)) if !path.is_empty() => Some(path),
        Ok(_) => None,
        Err(e) => {
            let lower = e.to_ascii_lowercase();
            // 用户点「取消」是正常流程，不是错误。
            if lower == "cancelled" || lower.contains("cancel") {
                log::info!("[vc] picker {kind} cancelled");
            } else {
                log::warn!("[vc] picker {kind} failed: {e}");
            }
            None
        }
    };
    let picked = match (result, request.kind) {
        (Some(path), PickKind::Save) => Picked::Saved { path: path.into(), file_type: None },
        (Some(path), _) => Picked::Paths(vec![path.into()]),
        (None, _) => Picked::Cancelled,
    };
    // 记住选择目录（Open/Save/Folder 都记，便于下次同 purpose 起步）。
    if let Picked::Paths(ref paths) = picked {
        if let Some(p) = paths.first() {
            if let Some(dir) = p.parent() {
                inner.last_folder.lock().unwrap_or_else(|e| e.into_inner()).insert(request.purpose.clone(), dir.to_path_buf());
            }
        }
    } else if let Picked::Saved { ref path, .. } = picked {
        if let Some(dir) = path.parent() {
            inner.last_folder.lock().unwrap_or_else(|e| e.into_inner()).insert(request.purpose.clone(), dir.to_path_buf());
        }
    }
    inner.answered.lock().unwrap_or_else(|e| e.into_inner()).insert(id.0, picked);
    inner.pending.lock().unwrap_or_else(|e| e.into_inner()).retain(|(pid, _)| *pid != id.0);
}

#[cfg(target_env = "ohos")]
impl Files for OhosFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        let id = self.alloc_id();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((id.0, request.clone()));
        let suggested = request
            .file_name
            .clone()
            .unwrap_or_else(|| request.suggested_extension.clone().unwrap_or_default());
        let inner = self.inner.clone();
        let req = request.clone();
        let kind = Self::bridge_kind(request.kind);
        std::thread::Builder::new()
            .name(format!("vc-picker-{}", id.0))
            .spawn(move || run_picker(&inner, id, req, kind, suggested, None))
            .ok();
        id
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        self.inner
            .answered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0)
    }

    fn forget(&self, id: PickId) {
        self.inner
            .answered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id.0);
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(pid, _)| *pid != id.0);
    }

    fn pending_pick(&self) -> Option<PendingPick> {
        let front = self.inner.pending.lock().ok()?.front()?.clone();
        Some(PendingPick { request: front.1, sheet: false })
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        std::fs::read(path).map_err(FileError::from)
    }

    fn write(&self, path: &Path, bytes: &[u8], _intent: WriteIntent) -> Result<bool, FileError> {
        // 原子写：temp + rename。`Ok(false)` 表示写在本地（非交给宿主页）。
        let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
        std::fs::write(&tmp, bytes).map_err(FileError::from)?;
        std::fs::rename(&tmp, path).map_err(FileError::from)?;
        Ok(false)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn last_folder(&self, purpose: &str) -> Option<PathBuf> {
        self.inner
            .last_folder
            .lock()
            .ok()?
            .get(purpose)
            .cloned()
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        let id = self.alloc_id();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((id.0, request.clone()));
        let suggested = request.file_name.clone().unwrap_or_default();
        let inner = self.inner.clone();
        let req = request.clone();
        std::thread::Builder::new()
            .name(format!("vc-saver-{}", id.0))
            .spawn(move || {
                // 弹保存选择器：把编码后字节交给 ArkTS 写盘（与 v0.24.1 download 通道一致）。
                run_picker(&inner, id, req, "save", suggested, Some(bytes));
            })
            .ok();
        id
    }

    fn can_pick(&self) -> bool {
        true
    }

    fn browser_saves(&self) -> bool {
        // 鸿蒙自己写盘（沙箱），不是交给浏览器下载。
        false
    }
}

#[cfg(not(target_env = "ohos"))]
#[allow(dead_code)]
pub struct OhosFiles;

#[cfg(not(target_env = "ohos"))]
impl OhosFiles {
    pub fn new(_root: &str) -> Self {
        OhosFiles
    }
}
