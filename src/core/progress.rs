use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

// 进度用万分点计数：0..10000 对应 0.00%..100.00%，百分比天然精确到小数点后两位。
const FULL: u64 = 10000;
// 各阶段占的万分点，加起来正好 10000。
const PHASE_READ_MFT: u64 = 4000;
const PHASE_EXPAND: u64 = 5500;
const PHASE_SAVE: u64 = 500;

pub struct Progress {
    done: AtomicU64,
    processed: AtomicU64,
    determinate: AtomicBool,
    stage: RwLock<String>,
    active: AtomicBool,
    started_at: AtomicI64,
    finished_at: AtomicI64,
}

impl Progress {
    /// 创建归零的进度对象。
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicU64::new(0),
            processed: AtomicU64::new(0),
            determinate: AtomicBool::new(true),
            stage: RwLock::new("准备中".into()),
            active: AtomicBool::new(false),
            started_at: AtomicI64::new(0),
            finished_at: AtomicI64::new(0),
        })
    }

    /// 以指定阶段名启动一次进度。
    pub fn start(&self, stage: &str) {
        self.done.store(0, Ordering::Relaxed);
        self.determinate.store(true, Ordering::Relaxed);
        self.set_stage(stage);
        self.started_at.store(now(), Ordering::Relaxed);
        self.finished_at.store(0, Ordering::Relaxed);
        self.active.store(true, Ordering::Relaxed);
    }

    /// 更新当前阶段文字。
    pub fn set_stage(&self, stage: &str) {
        if let Ok(mut g) = self.stage.write() {
            *g = stage.to_string();
        }
        self.set_processed(0);
    }

    /// 在总量未知的阶段显示活动状态和已处理数量。
    pub fn set_indeterminate(&self, stage: &str) {
        self.set_stage(stage);
        self.determinate.store(false, Ordering::Relaxed);
    }

    /// 更新当前阶段实际处理的条目数。
    pub fn set_processed(&self, count: u64) {
        self.processed.store(count, Ordering::Relaxed);
    }

    /// 读取当前阶段已处理的条目数。
    pub fn processed(&self) -> u64 {
        self.processed.load(Ordering::Relaxed)
    }

    /// 当前阶段是否有可计算的百分比。
    pub fn determinate(&self) -> bool {
        self.determinate.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    /// 累加万分点进度。
    pub fn add(&self, points: u64) {
        let prev = self.done.fetch_add(points, Ordering::Relaxed);
        if prev.saturating_add(points) >= FULL {
            self.done.store(FULL, Ordering::Relaxed);
        }
    }

    /// 把进度设为指定万分点。
    pub fn set_points(&self, points: u64) {
        self.done.store(points.min(FULL), Ordering::Relaxed);
        self.determinate.store(true, Ordering::Relaxed);
    }

    /// 标记完成并把进度置满。
    pub fn finish(&self) {
        self.set_points(FULL);
        self.set_stage("完成");
        self.finished_at.store(now(), Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
    }

    /// 标记失败并停计时。
    pub fn fail(&self) {
        self.set_stage("失败");
        self.finished_at.store(now(), Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
    }

    /// 读取当前万分点。
    pub fn points(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// 换算成百分比。
    pub fn percent(&self) -> f64 {
        self.points() as f64 / 100.0
    }

    /// 读取当前阶段文字。
    pub fn stage(&self) -> String {
        self.stage.read().map(|g| g.clone()).unwrap_or_else(|_| "未知".into())
    }

    /// 判断进度是否进行中。
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// 返回已用秒数。
    pub fn elapsed_secs(&self) -> u64 {
        let start = self.started_at.load(Ordering::Relaxed);
        if start == 0 { return 0; }
        let end = self.finished_at.load(Ordering::Relaxed);
        let at = if end > 0 { end } else { now() };
        (at - start).max(0) as u64
    }

    /// 渲染成一行给人看的进度条，百分比固定两位小数。
    pub fn render(&self) -> String {
        if !self.determinate() {
            return format!("{} · 已处理 {} 项 · 已用 {} 秒", self.stage(), self.processed(), self.elapsed_secs());
        }
        const WIDTH: usize = 24;
        let pct = self.percent();
        let filled = ((pct / 100.0 * WIDTH as f64).round() as usize).min(WIDTH);
        format!("{:.2}% [{}{}] {}  已用 {} 秒",
            pct, "█".repeat(filled), "░".repeat(WIDTH - filled),
            self.stage(), self.elapsed_secs())
    }
}

// 按「已完成 / 总数」换算本阶段应得的万分点，避免出现假进度。
/// 把已完成量按总数折算到权重区间。参数 done 为已完成，total 为总量，weight 为本阶段万分点。
pub fn scaled(done: u64, total: u64, weight: u64) -> u64 {
    if total == 0 { return 0; }
    ((done.min(total) as u128 * weight as u128) / total as u128) as u64
}

pub const WEIGHT_READ_MFT: u64 = PHASE_READ_MFT;
pub const WEIGHT_EXPAND: u64 = PHASE_EXPAND;
pub const WEIGHT_SAVE: u64 = PHASE_SAVE;

/// 返回当前 Unix 秒数。
fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证百分比精确到两位小数。
    fn percent_has_two_decimal_places() {
        let p = Progress::new();
        p.start("读磁盘总表");
        p.add(3742);
        assert_eq!(format!("{:.2}", p.percent()), "37.42");
        p.add(WEIGHT_SAVE);
        p.finish();
        assert_eq!(format!("{:.2}", p.percent()), "100.00");
        assert!(!p.active());
    }

    #[test]
    /// 未知总量使用实际计数，已知总量恢复百分比。
    fn unknown_total_uses_completed_items() {
        let p = Progress::new();
        p.start("准备");
        p.set_points(2_500);
        p.set_indeterminate("扫描目录");
        p.set_processed(1024);
        assert!(!p.determinate());
        assert!(p.render().contains("已处理 1024 项"));
        assert!(!p.render().contains('%'));
        p.set_stage("写入 SQLite");
        p.set_points(7_500);
        assert!(p.determinate());
        assert_eq!(p.processed(), 0);
        assert_eq!(p.percent(), 75.0);
    }

    #[test]
    /// 验证区间折算边界。
    fn scaled_maps_fraction_into_weight() {
        assert_eq!(scaled(0, 100, 4000), 0);
        assert_eq!(scaled(50, 100, 4000), 2000);
        assert_eq!(scaled(100, 100, 4000), 4000);
        assert_eq!(scaled(10, 0, 4000), 0);
        assert_eq!(scaled(999, 100, 4000), 4000);
    }

    #[test]
    /// 验证各阶段权重合计为满分。
    fn weights_sum_to_full() {
        assert_eq!(WEIGHT_READ_MFT + WEIGHT_EXPAND + WEIGHT_SAVE, 10000);
    }
}
