use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default auto-wait timeout for UIA elements to become enabled and position-stable.
pub const DEFAULT_AUTO_WAIT_MS: u64 = 5_000;

const SNAPSHOT_HISTORY_CAPACITY: usize = 4;

static NEXT_SNAPSHOT_REV: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UiaRefElement {
    pub ref_id: String,
    pub name: String,
    pub control_type: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub enabled: bool,
    pub interactive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaSnapshot {
    pub rev: u64,
    pub window: Option<String>,
    pub created_at_ms: u64,
    pub delivered: bool,
    pub raw_count: usize,
    pub pruned_count: usize,
    pub interactive_count: usize,
    pub is_sparse_tree: bool,
    pub elements: Vec<UiaRefElement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefLookupError {
    InvalidFormat(String),
    ObservationNotDelivered {
        rev: u64,
    },
    StaleRef {
        ref_id: String,
        requested_rev: u64,
        current_rev: u64,
    },
    NotFound {
        ref_id: String,
        current_rev: u64,
    },
    AmbiguousTarget {
        query: String,
        candidates: Vec<String>,
    },
}

impl RefLookupError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidFormat(_) => "INVALID_REF_FORMAT",
            Self::ObservationNotDelivered { .. } => "OBSERVATION_NOT_DELIVERED",
            Self::StaleRef { .. } => "STALE_REF",
            Self::NotFound { .. } => "REF_NOT_FOUND",
            Self::AmbiguousTarget { .. } => "AMBIGUOUS_TARGET",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::InvalidFormat(raw) => {
                format!("Invalid UIA ref '{raw}'; expected '@s<rev>:e<idx>'")
            }
            Self::ObservationNotDelivered { rev } => {
                format!("Snapshot @s{rev} has not been delivered yet")
            }
            Self::StaleRef {
                ref_id,
                requested_rev,
                current_rev,
            } => format!(
                "Ref '{ref_id}' is stale (requested rev {requested_rev}, current rev {current_rev})"
            ),
            Self::NotFound {
                ref_id,
                current_rev,
            } => format!("Ref '{ref_id}' was not found in snapshot rev {current_rev}"),
            Self::AmbiguousTarget { query, candidates } => format!(
                "Ambiguous target for query '{query}'; candidates: {}",
                candidates.join(", ")
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Default)]
struct SnapshotStore {
    history: VecDeque<UiaSnapshot>,
    latest_rev: Option<u64>,
}

fn snapshot_store() -> &'static Mutex<SnapshotStore> {
    static STORE: OnceLock<Mutex<SnapshotStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(SnapshotStore::default()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn is_interactive_control_type(control_type: &str) -> bool {
    matches!(
        control_type,
        "Button"
            | "Edit"
            | "ComboBox"
            | "CheckBox"
            | "RadioButton"
            | "MenuItem"
            | "TabItem"
            | "ListItem"
            | "TreeItem"
            | "Hyperlink"
            | "Slider"
            | "Spinner"
            | "SplitButton"
            | "DataItem"
            | "MenuBar"
            | "ToolBar"
            | "Document"
            | "Window"
    )
}

fn is_static_clutter_control_type(control_type: &str) -> bool {
    matches!(
        control_type,
        "Pane" | "Group" | "Custom" | "ScrollBar" | "Separator" | "Thumb" | "Header" | "StatusBar"
    )
}

fn get_i32_field(obj: &serde_json::Map<String, Value>, keys: &[&str], default: i32) -> i32 {
    for key in keys {
        if let Some(val) = obj.get(*key) {
            if let Some(n) = val.as_i64() {
                return n as i32;
            }
            if let Some(f) = val.as_f64() {
                return f.round() as i32;
            }
        }
    }
    default
}

fn get_optional_i32_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(val) = obj.get(*key) {
            if let Some(n) = val.as_i64() {
                return Some(n as i32);
            }
            if let Some(f) = val.as_f64() {
                return Some(f.round() as i32);
            }
        }
    }
    None
}

fn matches_drill_down(name: &str, control_type: &str, drill_down_query: Option<&str>) -> bool {
    let Some(q) = drill_down_query.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let q_lower = q.to_lowercase();
    name.to_lowercase().contains(&q_lower) || control_type.to_lowercase().contains(&q_lower)
}

fn is_generic_or_empty_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed.to_lowercase().as_str(),
        "button" | "pane" | "group" | "custom" | "text" | "label" | "control" | "element"
    )
}

pub fn prune_uia_elements(
    raw: &[Value],
    max_items: usize,
    drill_down_query: Option<&str>,
) -> Vec<UiaRefElement> {
    struct ParsedElem {
        name: String,
        control_type: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        enabled: bool,
        interactive: bool,
        has_bbox: bool,
    }

    let mut parsed = Vec::new();
    for val in raw {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let control_type = obj
            .get("control_type")
            .or_else(|| obj.get("controlType"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .trim()
            .to_string();

        let width_opt = get_optional_i32_field(obj, &["width", "w"]);
        let height_opt = get_optional_i32_field(obj, &["height", "h"]);
        if let (Some(w), Some(h)) = (width_opt, height_opt) {
            if w <= 0 || h <= 0 {
                continue;
            }
        }

        let x = get_i32_field(obj, &["x", "center_x", "cx"], 0);
        let y = get_i32_field(obj, &["y", "center_y", "cy"], 0);
        let width = width_opt.unwrap_or(0);
        let height = height_opt.unwrap_or(0);
        let has_bbox = width_opt.is_some() && height_opt.is_some();

        let enabled = obj
            .get("enabled")
            .or_else(|| obj.get("is_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let interactive = is_interactive_control_type(&control_type);

        parsed.push(ParsedElem {
            name,
            control_type,
            x,
            y,
            width,
            height,
            enabled,
            interactive,
            has_bbox,
        });
    }

    let interactive_boxes: Vec<(i32, i32, i32, i32)> = parsed
        .iter()
        .filter(|e| e.interactive && e.has_bbox)
        .map(|e| (e.x, e.y, e.width, e.height))
        .collect();

    let mut filtered = Vec::new();
    for elem in parsed {
        if !elem.interactive && is_static_clutter_control_type(&elem.control_type) {
            let matched = matches_drill_down(&elem.name, &elem.control_type, drill_down_query);
            if !matched {
                if elem.name.is_empty() {
                    continue;
                }
                if elem.has_bbox {
                    let duplicates_interactive_bbox =
                        interactive_boxes.iter().any(|(ix, iy, iw, ih)| {
                            (elem.x - ix).abs() <= 4
                                && (elem.y - iy).abs() <= 4
                                && (elem.width - iw).abs() <= 4
                                && (elem.height - ih).abs() <= 4
                        });
                    if duplicates_interactive_bbox {
                        continue;
                    }
                }
            }
        }
        filtered.push(elem);
    }

    // Deduplicate identical (name, control_type, x, y) entries.
    let mut deduped: Vec<ParsedElem> = Vec::with_capacity(filtered.len());
    for elem in filtered {
        let duplicate = deduped.iter().any(|existing| {
            existing.name == elem.name
                && existing.control_type == elem.control_type
                && existing.x == elem.x
                && existing.y == elem.y
        });
        if !duplicate {
            deduped.push(elem);
        }
    }

    // Prioritize interactive controls first, then named text/labels, then remaining.
    deduped.sort_by(|a, b| {
        let rank_a = if a.interactive {
            0
        } else if !a.name.is_empty() {
            1
        } else {
            2
        };
        let rank_b = if b.interactive {
            0
        } else if !b.name.is_empty() {
            1
        } else {
            2
        };
        rank_a
            .cmp(&rank_b)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.y.cmp(&b.y))
            .then_with(|| a.x.cmp(&b.x))
    });

    if max_items > 0 && deduped.len() > max_items {
        deduped.truncate(max_items);
    }

    deduped
        .into_iter()
        .map(|e| UiaRefElement {
            ref_id: String::new(),
            name: e.name,
            control_type: e.control_type,
            x: e.x,
            y: e.y,
            width: e.width,
            height: e.height,
            enabled: e.enabled,
            interactive: e.interactive,
        })
        .collect()
}

pub fn create_snapshot(
    raw_elements: &[Value],
    window: Option<String>,
    max_items: usize,
    drill_down_query: Option<&str>,
    mark_delivered: bool,
) -> UiaSnapshot {
    let rev = NEXT_SNAPSHOT_REV.fetch_add(1, Ordering::SeqCst);
    let raw_count = raw_elements.len();
    let mut elements = prune_uia_elements(raw_elements, max_items, drill_down_query);
    for (i, el) in elements.iter_mut().enumerate() {
        el.ref_id = format!("@s{rev}:e{}", i + 1);
    }

    let pruned_count = elements.len();
    let interactive_count = elements.iter().filter(|e| e.interactive).count();
    let is_sparse_tree = interactive_count < 3;

    let snapshot = UiaSnapshot {
        rev,
        window,
        created_at_ms: now_ms(),
        delivered: mark_delivered,
        raw_count,
        pruned_count,
        interactive_count,
        is_sparse_tree,
        elements,
    };

    let mut store = snapshot_store().lock().unwrap_or_else(|e| e.into_inner());
    store.history.push_back(snapshot.clone());
    while store.history.len() > SNAPSHOT_HISTORY_CAPACITY {
        store.history.pop_front();
    }
    store.latest_rev = Some(rev);

    snapshot
}

pub fn mark_snapshot_delivered(rev: u64) {
    let mut store = snapshot_store().lock().unwrap_or_else(|e| e.into_inner());
    for snap in store.history.iter_mut() {
        if snap.rev == rev {
            snap.delivered = true;
        }
    }
}

pub fn latest_snapshot_rev() -> Option<u64> {
    let store = snapshot_store().lock().unwrap_or_else(|e| e.into_inner());
    store.latest_rev
}

pub fn parse_ref_id(raw: &str) -> Result<(u64, usize), RefLookupError> {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("@s") else {
        return Err(RefLookupError::InvalidFormat(raw.to_string()));
    };
    let Some((rev_str, elem_str)) = rest.split_once(":e") else {
        return Err(RefLookupError::InvalidFormat(raw.to_string()));
    };
    if rev_str.is_empty()
        || elem_str.is_empty()
        || !rev_str.chars().all(|c| c.is_ascii_digit())
        || !elem_str.chars().all(|c| c.is_ascii_digit())
    {
        return Err(RefLookupError::InvalidFormat(raw.to_string()));
    }
    let rev: u64 = rev_str
        .parse()
        .map_err(|_| RefLookupError::InvalidFormat(raw.to_string()))?;
    let idx: usize = elem_str
        .parse()
        .map_err(|_| RefLookupError::InvalidFormat(raw.to_string()))?;
    if rev == 0 || idx == 0 {
        return Err(RefLookupError::InvalidFormat(raw.to_string()));
    }
    Ok((rev, idx))
}

pub fn resolve_ref(ref_id: &str) -> Result<UiaRefElement, RefLookupError> {
    let (requested_rev, _idx) = parse_ref_id(ref_id)?;

    let store = snapshot_store().lock().unwrap_or_else(|e| e.into_inner());
    let Some(current_rev) = store.latest_rev else {
        return Err(RefLookupError::NotFound {
            ref_id: ref_id.to_string(),
            current_rev: 0,
        });
    };

    if requested_rev != current_rev {
        return Err(RefLookupError::StaleRef {
            ref_id: ref_id.to_string(),
            requested_rev,
            current_rev,
        });
    }

    let Some(snapshot) = store.history.iter().find(|s| s.rev == current_rev) else {
        return Err(RefLookupError::NotFound {
            ref_id: ref_id.to_string(),
            current_rev,
        });
    };

    if !snapshot.delivered {
        return Err(RefLookupError::ObservationNotDelivered { rev: current_rev });
    }

    snapshot
        .elements
        .iter()
        .find(|el| el.ref_id == ref_id.trim())
        .cloned()
        .ok_or_else(|| RefLookupError::NotFound {
            ref_id: ref_id.to_string(),
            current_rev,
        })
}

fn score_query_match(name: &str, query: &str) -> Option<f32> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let name_trimmed = name.trim();
    if name_trimmed.is_empty() {
        return None;
    }
    if name_trimmed == q {
        return Some(1.0);
    }
    let name_lower = name_trimmed.to_lowercase();
    let q_lower = q.to_lowercase();
    if name_lower == q_lower {
        return Some(0.95);
    }
    if name_lower.contains(&q_lower) {
        return Some(0.8);
    }
    None
}

pub fn resolve_unique_query(
    snapshot: &UiaSnapshot,
    query: &str,
) -> Result<UiaRefElement, RefLookupError> {
    let mut scored: Vec<(f32, &UiaRefElement)> = snapshot
        .elements
        .iter()
        .filter_map(|el| score_query_match(&el.name, query).map(|s| (s, el)))
        .collect();

    if scored.is_empty() {
        return Err(RefLookupError::NotFound {
            ref_id: query.to_string(),
            current_rev: snapshot.rev,
        });
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (!b.1.interactive).cmp(&(!a.1.interactive)))
    });

    let top_score = scored[0].0;
    let top_el = scored[0].1;

    let tied_distinct: Vec<&UiaRefElement> = scored
        .iter()
        .filter(|(score, el)| {
            (top_score - *score) <= 0.05
                && el.ref_id != top_el.ref_id
                && (el.interactive || top_el.interactive)
                && f64::hypot((el.x - top_el.x) as f64, (el.y - top_el.y) as f64) > 15.0
        })
        .map(|(_, el)| *el)
        .collect();

    if !tied_distinct.is_empty() {
        let mut candidates = vec![top_el.ref_id.clone()];
        for el in tied_distinct {
            if !candidates.contains(&el.ref_id) {
                candidates.push(el.ref_id.clone());
            }
        }
        return Err(RefLookupError::AmbiguousTarget {
            query: query.to_string(),
            candidates,
        });
    }

    Ok(top_el.clone())
}

pub fn auto_wait_for_stable<F>(
    timeout: Duration,
    poll_interval: Duration,
    mut fetch_fn: F,
) -> Result<UiaRefElement, String>
where
    F: FnMut() -> Option<UiaRefElement>,
{
    let deadline = Instant::now() + timeout;
    let mut prev_pos: Option<(i32, i32)> = None;

    loop {
        if let Some(el) = fetch_fn() {
            let visible_and_enabled = el.enabled && el.width > 0 && el.height > 0;
            if visible_and_enabled {
                if let Some((px, py)) = prev_pos {
                    let dx = (el.x - px).abs();
                    let dy = (el.y - py).abs();
                    if dx <= 2 && dy <= 2 {
                        return Ok(el);
                    }
                }
                prev_pos = Some((el.x, el.y));
            } else {
                prev_pos = None;
            }
        } else {
            prev_pos = None;
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out after {}ms waiting for enabled, position-stable UIA element",
                timeout.as_millis()
            ));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(poll_interval.min(remaining));
    }
}

pub fn rect_iou(a: RectPx, b: RectPx) -> f32 {
    let inter_left = a.left.max(b.left);
    let inter_top = a.top.max(b.top);
    let inter_right = a.right.min(b.right);
    let inter_bottom = a.bottom.min(b.bottom);

    let inter_w = (inter_right - inter_left).max(0) as f32;
    let inter_h = (inter_bottom - inter_top).max(0) as f32;
    let inter_area = inter_w * inter_h;
    if inter_area <= 0.0 {
        return 0.0;
    }

    let area_a = ((a.right - a.left).max(0) as f32) * ((a.bottom - a.top).max(0) as f32);
    let area_b = ((b.right - b.left).max(0) as f32) * ((b.bottom - b.top).max(0) as f32);
    let union_area = area_a + area_b - inter_area;
    if union_area <= 0.0 {
        return 0.0;
    }
    inter_area / union_area
}

fn element_rect(el: &UiaRefElement) -> RectPx {
    let half_w = el.width / 2;
    let half_h = el.height / 2;
    RectPx {
        left: el.x - half_w,
        top: el.y - half_h,
        right: el.x + half_w,
        bottom: el.y + half_h,
    }
}

pub fn fuse_uia_and_ocr(
    uia: &[UiaRefElement],
    ocr_boxes: &[(String, RectPx)],
    iou_threshold: f32,
) -> Vec<UiaRefElement> {
    let mut fused = uia.to_vec();
    let uia_rects: Vec<RectPx> = fused.iter().map(element_rect).collect();

    for (text, ocr_rect) in ocr_boxes {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut best_idx: Option<usize> = None;
        let mut best_iou: f32 = 0.0;

        for (idx, u_rect) in uia_rects.iter().enumerate() {
            let iou = rect_iou(*u_rect, *ocr_rect);
            if iou >= iou_threshold && iou > best_iou {
                best_iou = iou;
                best_idx = Some(idx);
            }
        }

        if let Some(idx) = best_idx {
            if is_generic_or_empty_name(&fused[idx].name) {
                fused[idx].name = trimmed.to_string();
            }
            continue;
        }

        let overlaps_any_named_uia = fused.iter().enumerate().any(|(idx, el)| {
            !is_generic_or_empty_name(&el.name)
                && rect_iou(uia_rects[idx], *ocr_rect) >= iou_threshold
        });

        if !overlaps_any_named_uia {
            let width = (ocr_rect.right - ocr_rect.left).max(0);
            let height = (ocr_rect.bottom - ocr_rect.top).max(0);
            let cx = ocr_rect.left + width / 2;
            let cy = ocr_rect.top + height / 2;
            fused.push(UiaRefElement {
                ref_id: format!("ocr:{}", fused.len() + 1),
                name: trimmed.to_string(),
                control_type: "OcrText".to_string(),
                x: cx,
                y: cy,
                width,
                height,
                enabled: true,
                interactive: false,
            });
        }
    }

    fused
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static TEST_STORE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_ref_id_valid_and_rejects_coords_or_zero() {
        assert_eq!(parse_ref_id("@s1:e5"), Ok((1, 5)));
        assert_eq!(parse_ref_id("  @s12:e3  "), Ok((12, 3)));
        assert!(parse_ref_id("100,200").is_err());
        assert!(parse_ref_id("@s0:e0").is_err());
        assert!(parse_ref_id("@s0:e1").is_err());
        assert!(parse_ref_id("@s1:e0").is_err());
        assert!(parse_ref_id("s1:e1").is_err());
    }

    #[test]
    fn stale_ref_when_newer_snapshot_supersedes_older() {
        let _guard = TEST_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let raw = vec![json!({
            "name": "OK",
            "control_type": "Button",
            "x": 100,
            "y": 200,
            "width": 80,
            "height": 30,
            "enabled": true
        })];

        let snap1 = create_snapshot(&raw, Some("App".into()), 50, None, true);
        let snap2 = create_snapshot(&raw, Some("App".into()), 50, None, true);

        let old_ref = &snap1.elements[0].ref_id;
        let err = resolve_ref(old_ref).expect_err("expected STALE_REF");
        assert_eq!(err.code(), "STALE_REF");
        assert_eq!(
            err,
            RefLookupError::StaleRef {
                ref_id: old_ref.clone(),
                requested_rev: snap1.rev,
                current_rev: snap2.rev,
            }
        );
    }

    #[test]
    fn observation_not_delivered_then_succeeds_after_mark_delivered() {
        let _guard = TEST_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let raw = vec![json!({
            "name": "Save",
            "control_type": "Button",
            "x": 50,
            "y": 60,
            "width": 70,
            "height": 28,
            "enabled": true
        })];

        let snap = create_snapshot(&raw, None, 50, None, false);
        let ref_id = &snap.elements[0].ref_id;

        let err = resolve_ref(ref_id).expect_err("expected ObservationNotDelivered");
        assert_eq!(
            err,
            RefLookupError::ObservationNotDelivered { rev: snap.rev }
        );

        mark_snapshot_delivered(snap.rev);
        let resolved = resolve_ref(ref_id).expect("expected ref to resolve after delivery");
        assert_eq!(resolved.name, "Save");
    }

    #[test]
    fn ambiguous_target_when_two_submit_buttons_far_apart() {
        let snapshot = UiaSnapshot {
            rev: 7,
            window: None,
            created_at_ms: 0,
            delivered: true,
            raw_count: 2,
            pruned_count: 2,
            interactive_count: 2,
            is_sparse_tree: false,
            elements: vec![
                UiaRefElement {
                    ref_id: "@s7:e1".into(),
                    name: "Submit".into(),
                    control_type: "Button".into(),
                    x: 100,
                    y: 100,
                    width: 80,
                    height: 30,
                    enabled: true,
                    interactive: true,
                },
                UiaRefElement {
                    ref_id: "@s7:e2".into(),
                    name: "Submit".into(),
                    control_type: "Button".into(),
                    x: 500,
                    y: 400,
                    width: 80,
                    height: 30,
                    enabled: true,
                    interactive: true,
                },
            ],
        };

        let err = resolve_unique_query(&snapshot, "Submit").expect_err("expected AMBIGUOUS_TARGET");
        assert_eq!(err.code(), "AMBIGUOUS_TARGET");
        match err {
            RefLookupError::AmbiguousTarget { candidates, .. } => {
                assert!(candidates.contains(&"@s7:e1".to_string()));
                assert!(candidates.contains(&"@s7:e2".to_string()));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn skeleton_pruning_drops_noise_and_keeps_negative_coords() {
        let raw = vec![
            json!({ "name": "", "control_type": "Pane", "x": -1200, "y": -300, "width": 800, "height": 600, "enabled": true }),
            json!({ "name": "", "control_type": "Group", "x": -1100, "y": -250, "width": 400, "height": 200, "enabled": true }),
            json!({ "name": "Dock Button", "control_type": "Button", "x": -1150, "y": -280, "width": 90, "height": 32, "enabled": true }),
            json!({ "name": "Zero", "control_type": "Button", "x": 10, "y": 10, "width": 0, "height": 20, "enabled": true }),
        ];

        let pruned = prune_uia_elements(&raw, 50, None);
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].name, "Dock Button");
        assert_eq!(pruned[0].x, -1150);
        assert_eq!(pruned[0].y, -280);
        assert!(pruned[0].interactive);
    }

    #[test]
    fn auto_wait_for_stable_waits_for_enabled_and_stationary() {
        let states = [
            Some(UiaRefElement {
                ref_id: "@s1:e1".into(),
                name: "Continue".into(),
                control_type: "Button".into(),
                x: 100,
                y: 100,
                width: 80,
                height: 30,
                enabled: false,
                interactive: true,
            }),
            Some(UiaRefElement {
                ref_id: "@s1:e1".into(),
                name: "Continue".into(),
                control_type: "Button".into(),
                x: 100,
                y: 100,
                width: 80,
                height: 30,
                enabled: true,
                interactive: true,
            }),
            Some(UiaRefElement {
                ref_id: "@s1:e1".into(),
                name: "Continue".into(),
                control_type: "Button".into(),
                x: 180,
                y: 100,
                width: 80,
                height: 30,
                enabled: true,
                interactive: true,
            }),
            Some(UiaRefElement {
                ref_id: "@s1:e1".into(),
                name: "Continue".into(),
                control_type: "Button".into(),
                x: 181,
                y: 100,
                width: 80,
                height: 30,
                enabled: true,
                interactive: true,
            }),
        ];
        let mut idx = 0usize;

        let res =
            auto_wait_for_stable(Duration::from_millis(500), Duration::from_millis(5), || {
                let out = states.get(idx).cloned().flatten();
                idx += 1;
                out
            });

        let el = res.expect("expected stable element");
        assert_eq!(el.x, 181);
        assert!(el.enabled);
    }

    #[test]
    fn rect_iou_and_fuse_uia_and_ocr() {
        let a = RectPx {
            left: 0,
            top: 0,
            right: 100,
            bottom: 40,
        };
        let b = RectPx {
            left: 10,
            top: 0,
            right: 110,
            bottom: 40,
        };
        let iou = rect_iou(a, b);
        assert!((iou - (90.0 / 110.0)).abs() < 1e-4);

        let uia = vec![UiaRefElement {
            ref_id: "@s3:e1".into(),
            name: String::new(),
            control_type: "Button".into(),
            x: 50,
            y: 20,
            width: 100,
            height: 40,
            enabled: true,
            interactive: true,
        }];

        let ocr_boxes = vec![
            ("Deploy".to_string(), a),
            (
                "Status: Ready".to_string(),
                RectPx {
                    left: 300,
                    top: 300,
                    right: 420,
                    bottom: 330,
                },
            ),
        ];

        let fused = fuse_uia_and_ocr(&uia, &ocr_boxes, 0.35);
        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].name, "Deploy");
        assert_eq!(fused[0].control_type, "Button");
        assert_eq!(fused[1].name, "Status: Ready");
        assert_eq!(fused[1].control_type, "OcrText");
    }
}
