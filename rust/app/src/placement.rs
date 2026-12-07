//! 初始窗口定位的纯函数。
//!
//! 全部使用物理像素，便于直接对接 Win32 的 `GetCursorPos` / `GetMonitorInfoW`。
//! 输入坐标可能为负（位于主屏左侧/上方），算法必须原样支持。

/// 工作区矩形：左上角坐标加宽高。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WorkArea {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// 计算窗口左上角坐标：以鼠标为中心，再收敛到显示器工作区内。
///
/// - 窗口比工作区小时，保证完整落在工作区内；
/// - 窗口比工作区大时，贴住工作区左上角（优先保证标题/顶部内容可见）；
/// - 工作区坐标为负（副屏在主屏左侧/上方）时同样成立。
pub fn compute_initial_position(
    cursor: (i32, i32),
    window_size: (i32, i32),
    work_area: WorkArea,
) -> (i32, i32) {
    let (cursor_x, cursor_y) = (i64::from(cursor.0), i64::from(cursor.1));
    let (window_w, window_h) = (i64::from(window_size.0), i64::from(window_size.1));
    let (work_x, work_y) = (i64::from(work_area.x), i64::from(work_area.y));
    let (work_w, work_h) = (i64::from(work_area.width), i64::from(work_area.height));

    let desired_x = cursor_x - window_w / 2;
    let desired_y = cursor_y - window_h / 2;

    let x = clamp_axis(desired_x, work_x, work_w, window_w);
    let y = clamp_axis(desired_y, work_y, work_h, window_h);

    (x as i32, y as i32)
}

fn clamp_axis(desired: i64, work_origin: i64, work_size: i64, window_size: i64) -> i64 {
    if window_size >= work_size {
        // 窗口装不下：贴工作区起点，避免出现负的可见区域。
        work_origin
    } else {
        desired.clamp(work_origin, work_origin + work_size - window_size)
    }
}

#[cfg(test)]
mod tests {
    use super::{WorkArea, compute_initial_position};

    fn work(x: i32, y: i32, width: i32, height: i32) -> WorkArea {
        WorkArea::new(x, y, width, height)
    }

    #[test]
    fn centers_on_cursor_inside_work_area() {
        let pos = compute_initial_position((1000, 500), (420, 800), work(0, 0, 1920, 1040));
        assert_eq!(pos, (790, 100));
    }

    #[test]
    fn clamps_at_right_edge() {
        let pos = compute_initial_position((1900, 500), (420, 800), work(0, 0, 1920, 1040));
        assert_eq!(pos, (1500, 100));
    }

    #[test]
    fn clamps_at_bottom_edge() {
        let pos = compute_initial_position((1000, 1030), (420, 800), work(0, 0, 1920, 1040));
        assert_eq!(pos, (790, 240));
    }

    #[test]
    fn supports_negative_coordinate_secondary_monitor() {
        let pos = compute_initial_position((-100, 500), (420, 800), work(-1920, 0, 1920, 1040));
        // 鼠标靠近该副屏右边缘，窗口必须整体留在副屏内。
        assert_eq!(pos, (-420, 100));
    }

    #[test]
    fn oversize_window_sticks_to_work_area_origin() {
        let pos = compute_initial_position((900, 500), (3000, 2000), work(0, 0, 1920, 1040));
        assert_eq!(pos, (0, 0));
    }

    #[test]
    fn clamps_near_top_left_corner() {
        let pos = compute_initial_position((10, 10), (420, 800), work(0, 0, 1920, 1040));
        assert_eq!(pos, (0, 0));
    }

    #[test]
    fn keeps_negative_work_area_when_window_is_oversize() {
        let pos =
            compute_initial_position((-1900, 10), (2000, 1200), work(-1920, -100, 1920, 1040));
        assert_eq!(pos, (-1920, -100));
    }
}
