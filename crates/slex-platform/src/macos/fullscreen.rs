use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::display::CGDisplay;
use core_graphics::geometry::CGRect;
use core_graphics::window::{
    create_description_from_array, create_window_list, kCGNullWindowID,
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
};
use objc2_app_kit::NSWorkspace;

use crate::traits::FullscreenDetector;

pub struct MacFullscreenDetector;

fn dict_i64(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<i64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    val.downcast::<CFNumber>()?.to_i64()
}

fn dict_f64(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<f64> {
    let cf_key = CFString::new(key);
    let val = dict.find(&cf_key)?;
    val.downcast::<CFNumber>()?.to_f64()
}

fn dict_bounds(dict: &CFDictionary<CFString, CFType>) -> Option<(f64, f64, f64, f64)> {
    let cf_key = CFString::new("kCGWindowBounds");
    let val = dict.find(&cf_key)?;
    let raw_dict = val.downcast::<CFDictionary>()?;
    // SAFETY: `kCGWindowBounds` is always a `CFDictionary<CFString, CFNumber>` from Quartz.
    let typed: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_get_rule(raw_dict.as_concrete_TypeRef()) };
    let x = dict_f64(&typed, "X")?;
    let y = dict_f64(&typed, "Y")?;
    let w = dict_f64(&typed, "Width")?;
    let h = dict_f64(&typed, "Height")?;
    Some((x, y, w, h))
}

fn covers_display(win: (f64, f64, f64, f64), display: CGRect) -> bool {
    const TOL: f64 = 1.0;
    let (wx, wy, ww, wh) = win;
    let dx = display.origin.x;
    let dy = display.origin.y;
    let dw = display.size.width;
    let dh = display.size.height;
    wx <= dx + TOL
        && wy <= dy + TOL
        && (wx + ww) >= (dx + dw) - TOL
        && (wy + wh) >= (dy + dh) - TOL
}

impl FullscreenDetector for MacFullscreenDetector {
    fn is_foreground_fullscreen(&self) -> bool {
        let workspace = NSWorkspace::sharedWorkspace();
        let Some(front_app) = workspace.frontmostApplication() else {
            return false;
        };
        let front_pid = front_app.processIdentifier();
        if front_pid <= 0 || front_pid == std::process::id() as i32 {
            return false;
        }

        let display_bounds: Vec<CGRect> = CGDisplay::active_displays()
            .unwrap_or_default()
            .into_iter()
            .map(|id| CGDisplay::new(id).bounds())
            .collect();
        if display_bounds.is_empty() {
            return false;
        }

        let Some(win_ids) = create_window_list(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        ) else {
            return false;
        };
        let Some(descriptions) = create_description_from_array(win_ids) else {
            return false;
        };

        for dict in descriptions.iter() {
            let Some(owner_pid) = dict_i64(&dict, "kCGWindowOwnerPID") else {
                continue;
            };
            if owner_pid != i64::from(front_pid) {
                continue;
            }
            let layer = dict_i64(&dict, "kCGWindowLayer").unwrap_or(-1);
            if layer != 0 {
                continue;
            }
            let alpha = dict_f64(&dict, "kCGWindowAlpha").unwrap_or(1.0);
            if alpha <= 0.0 {
                continue;
            }
            if let Some(bounds) = dict_bounds(&dict)
                && display_bounds.iter().any(|&db| covers_display(bounds, db))
            {
                return true;
            }
        }

        false
    }
}
