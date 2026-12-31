//! Fast, non-LLM visual grounding layer for `gui_agent`.
//!
//! Runs a sub-second Tier-1 OCR + semantic/fuzzy/bilingual/spatial matcher
//! before waking up any local VLM (`llama-server`) or calling a cloud vision API.
//!
//! On Windows, uses the native in-process `Windows.Media.Ocr` (WinRT) engine
//! directly on an in-memory screenshot (zero disk I/O, zero external model files,
//! ~100-250 ms end-to-end).

#[cfg(windows)]
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct OcrCandidate {
    pub text: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone)]
pub struct GroundingMatch {
    pub text: String,
    pub x: i64,
    pub y: i64,
    pub score: f64,
    pub ocr_ms: u64,
    pub screen_w: i64,
    pub screen_h: i64,
}

#[allow(dead_code)]
const OCR_MATCH_THRESHOLD: f64 = 0.62;

/// Try to locate a UI element by visible text using native OS OCR + fuzzy/semantic scoring.
pub fn locate_via_ocr(goal: &str) -> Result<Option<GroundingMatch>, String> {
    let img = crate::screen_stream::capture_fast_frame()
        .map(|f| f.image)
        .or_else(|_| crate::media::capture_primary_screen_image())?;
    locate_via_ocr_in_image(goal, &img)
}

/// Same as `locate_via_ocr`, but reuses an already-captured screenshot to avoid duplicate capture overhead.
pub fn locate_via_ocr_in_image(
    goal: &str,
    img: &image::DynamicImage,
) -> Result<Option<GroundingMatch>, String> {
    #[cfg(windows)]
    {
        locate_via_windows_ocr(goal, img)
    }
    #[cfg(not(windows))]
    {
        let _ = (goal, img);
        Ok(None)
    }
}

/// Score a UIA or OCR candidate text + center coordinates against a natural-language goal.
/// Returns a confidence score in `[0.0, 1.0]`.
pub fn score_grounding_candidate(
    goal: &str,
    candidate: &str,
    cx: i64,
    cy: i64,
    screen_w: i64,
    screen_h: i64,
) -> f64 {
    let goal_norm = normalize_text(goal);
    let cand_norm = normalize_text(candidate);
    if goal_norm.is_empty() || cand_norm.is_empty() {
        return 0.0;
    }

    let spatial = extract_spatial_hints(&goal_norm);
    let spatial_bonus = compute_spatial_bonus(&spatial, cx, cy, screen_w, screen_h);

    // 1. Exact match on full normalized string.
    if goal_norm == cand_norm {
        return (0.96 + spatial_bonus).min(1.0);
    }

    let goal_tokens = extract_core_tokens(&goal_norm);
    let cand_tokens = tokenize(&cand_norm);
    if goal_tokens.is_empty() || cand_tokens.is_empty() {
        return 0.0;
    }

    // Reject single-character OCR noise unless the goal itself is 1 character.
    if cand_norm.chars().count() <= 1 && goal_norm.chars().count() > 1 {
        return 0.0;
    }

    let goal_core_phrase = goal_tokens.join(" ");
    let cand_phrase = cand_tokens.join(" ");

    // 2. Exact match on core tokens (after stripping "blue", "button", "on", "at top left", etc.).
    if cand_phrase == goal_core_phrase {
        return (0.94 + spatial_bonus).min(1.0);
    }

    // 3. Contiguous phrase match: e.g. goal core = "search orders flipkart", cand = "search orders".
    let phrase_bonus = if goal_core_phrase.contains(&cand_phrase) && cand_tokens.len() >= 2 {
        0.10
    } else if cand_phrase.contains(&goal_core_phrase) && !goal_tokens.is_empty() {
        0.08
    } else {
        0.0
    };

    // 4. Token-level fuzzy + bilingual matching (precision & recall).
    let mut cand_matched = 0.0_f64;
    for ct in &cand_tokens {
        let best = goal_tokens
            .iter()
            .map(|gt| token_similarity(gt, ct))
            .fold(0.0_f64, f64::max);
        cand_matched += best;
    }

    let mut goal_matched = 0.0_f64;
    for gt in &goal_tokens {
        let best = cand_tokens
            .iter()
            .map(|ct| token_similarity(gt, ct))
            .fold(0.0_f64, f64::max);
        goal_matched += best;
    }

    let precision = cand_matched / (cand_tokens.len() as f64);
    let recall = goal_matched / (goal_tokens.len() as f64);
    if precision < 0.45 || recall < 0.30 {
        return 0.0;
    }

    // Weight precision higher than recall because goals often include context words
    // like "on Flipkart" or "in Chrome" that are not part of the button label itself.
    let f_score = (1.6 * precision * recall) / (0.6 * precision + recall).max(1e-6);

    // Slight boost for multi-word exact-ish matches over single-word matches when goal has >=2 core words.
    let multi_word_bonus = if cand_tokens.len() >= 2 && precision >= 0.85 {
        0.06
    } else {
        0.0
    };

    (f_score + phrase_bonus + multi_word_bonus + spatial_bonus).clamp(0.0, 1.0)
}

#[derive(Default)]
struct SpatialHints {
    top: bool,
    bottom: bool,
    left: bool,
    right: bool,
    center: bool,
}

fn extract_spatial_hints(norm: &str) -> SpatialHints {
    let mut h = SpatialHints::default();
    for tok in norm.split_whitespace() {
        match tok {
            "top" | "upper" | "сверху" | "вверху" | "верхний" | "верхняя" | "верхнем" => {
                h.top = true
            }
            "bottom" | "lower" | "снизу" | "внизу" | "нижний" | "нижняя" | "нижнем" => {
                h.bottom = true
            }
            "left" | "слева" | "левый" | "левая" | "левом" => h.left = true,
            "right" | "справа" | "правый" | "правая" | "правом" => {
                h.right = true
            }
            "center" | "middle" | "центр" | "центре" | "центру" | "посередине" => {
                h.center = true
            }
            _ => {}
        }
    }
    h
}

fn compute_spatial_bonus(
    hints: &SpatialHints,
    cx: i64,
    cy: i64,
    screen_w: i64,
    screen_h: i64,
) -> f64 {
    if screen_w <= 0 || screen_h <= 0 {
        return 0.0;
    }
    let nx = (cx as f64 / screen_w as f64).clamp(0.0, 1.0);
    let ny = (cy as f64 / screen_h as f64).clamp(0.0, 1.0);
    let mut bonus = 0.0;
    if hints.top {
        bonus += if ny < 0.35 { 0.05 } else { -0.05 };
    }
    if hints.bottom {
        bonus += if ny > 0.65 { 0.05 } else { -0.05 };
    }
    if hints.left {
        bonus += if nx < 0.38 { 0.05 } else { -0.05 };
    }
    if hints.right {
        bonus += if nx > 0.62 { 0.05 } else { -0.05 };
    }
    if hints.center {
        let dist = ((nx - 0.5).powi(2) + (ny - 0.5).powi(2)).sqrt();
        bonus += if dist < 0.30 { 0.04 } else { -0.03 };
    }
    bonus
}

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn tokenize(norm: &str) -> Vec<String> {
    norm.split_whitespace().map(ToOwned::to_owned).collect()
}

fn is_gui_stopword(tok: &str) -> bool {
    matches!(
        tok,
        // English UI / visual / spatial fillers
        "the" | "a" | "an" | "on" | "in" | "at" | "of" | "to" | "for" | "from" | "with"
            | "button" | "btn" | "icon" | "link" | "field" | "input" | "box" | "bar" | "tab"
            | "menu" | "logo" | "text" | "label" | "item" | "option" | "page" | "screen"
            | "app" | "window" | "click" | "press" | "tap" | "open" | "find" | "locate"
            | "blue" | "red" | "green" | "yellow" | "orange" | "white" | "black" | "gray"
            | "grey" | "dark" | "light" | "small" | "big" | "large" | "main"
            | "top" | "bottom" | "left" | "right" | "upper" | "lower" | "center" | "middle"
            // Russian UI / visual / spatial fillers
            | "на" | "в" | "во" | "у" | "к" | "с" | "по" | "из" | "для" | "и" | "или"
            | "кнопка" | "кнопку" | "кнопки" | "иконка" | "иконку" | "поле" | "ссылка"
            | "ссылку" | "вкладка" | "вкладку" | "меню" | "логотип" | "текст" | "элемент"
            | "нажать" | "кликнуть" | "открыть" | "найти"
            | "синяя" | "синюю" | "красная" | "красную" | "зелёная" | "зеленая" | "белая"
            | "чёрная" | "черная" | "серая"
            | "сверху" | "снизу" | "слева" | "справа" | "вверху" | "внизу" | "центре"
            | "центру" | "верхний" | "верхняя" | "верхнем" | "нижний" | "нижняя"
            | "левый" | "левая" | "левом" | "правый" | "правая" | "правом"
    )
}

fn extract_core_tokens(norm: &str) -> Vec<String> {
    let filtered: Vec<String> = norm
        .split_whitespace()
        .filter(|t| !is_gui_stopword(t))
        .map(ToOwned::to_owned)
        .collect();
    if filtered.is_empty() {
        tokenize(norm)
    } else {
        filtered
    }
}

fn bilingual_synonyms(tok: &str) -> &'static [&'static str] {
    match tok {
        "поиск" | "поиска" | "найти" | "искать" => &["search", "find"],
        "search" | "find" => &["поиск", "поиска", "найти"],
        "заказ" | "заказы" | "заказов" | "заказа" => &["order", "orders"],
        "order" | "orders" => &["заказ", "заказы", "заказов"],
        "корзина" | "корзину" | "корзины" => &["cart", "bag", "basket"],
        "cart" | "bag" => &["корзина", "корзину"],
        "войти" | "вход" | "логин" => &["login", "signin", "sign"],
        "login" | "signin" => &["войти", "вход"],
        "настройки" | "настройка" | "параметры" => &[
            "settings",
            "preferences",
            "options",
            "параметры",
            "настройки",
        ],
        "settings" => &["настройки", "параметры"],
        "история" | "историю" | "истории" => &["history"],
        "history" => &["история", "историю"],
        "профиль" | "аккаунт" => &["profile", "account"],
        "profile" | "account" => &["профиль", "аккаунт"],
        "адрес" | "адресная" | "адресной" | "строка" => {
            &["address", "url"]
        }
        "address" => &["адрес", "адресная", "адресной"],
        "главная" | "домой" => &["home"],
        "home" => &["главная", "домой"],
        "назад" => &["back"],
        "back" => &["назад"],
        "далее" | "вперед" | "вперёд" => &["next", "forward", "continue"],
        "next" | "continue" => &["далее", "продолжить"],
        "сохранить" => &["save"],
        "save" => &["сохранить"],
        "отмена" | "отменить" => &["cancel"],
        "cancel" => &["отмена", "отменить"],
        "закрыть" => &["close"],
        "close" => &["закрыть"],
        "удалить" => &["delete", "remove"],
        "delete" | "remove" => &["удалить"],
        "обновить" | "обновление" => &["refresh", "reload", "update"],
        "refresh" | "reload" | "update" => &["обновить", "обновление"],
        "мои" | "мой" => &["my"],
        "my" => &["мои", "мой"],
        "блютуз" | "блютус" => &["bluetooth"],
        "bluetooth" => &["блютуз", "блютус"],
        "пуск" => &["start"],
        "start" => &["пуск"],
        "устройство" | "устройства" | "устройств" => {
            &["device", "devices"]
        }
        "device" | "devices" => &["устройство", "устройства"],
        "добавить" | "добавление" => &["add"],
        "add" => &["добавить"],
        "проверить" | "проверка" => &["check"],
        "check" => &["проверить"],
        "винда" | "винды" | "виндовс" => &["windows"],
        "windows" => &["винда", "винды"],
        _ => &[],
    }
}

fn token_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if bilingual_synonyms(a).contains(&b) || bilingual_synonyms(b).contains(&a) {
        return 0.92;
    }
    let a_len = a.chars().count();
    let b_len = b.chars().count();
    if a_len >= 4 && b_len >= 4 {
        // Prefix/stem match (handles Russian inflections like "адресная" vs "адресной", "order" vs "orders").
        let common_prefix = a
            .chars()
            .zip(b.chars())
            .take_while(|(ca, cb)| ca == cb)
            .count();
        let max_len = a_len.max(b_len);
        if common_prefix >= 4 && (common_prefix as f64 / max_len as f64) >= 0.72 {
            return 0.88;
        }
        // OCR typo tolerance: Levenshtein distance <= 1 for tokens of length >= 5.
        if max_len >= 5 && a_len.abs_diff(b_len) <= 1 && levenshtein(a, b) <= 1 {
            return 0.84;
        }
    }
    0.0
}

fn levenshtein(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=bv.len()).collect();
    let mut curr = vec![0usize; bv.len() + 1];
    for (i, &ac) in av.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in bv.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bv.len()]
}

#[cfg(windows)]
fn locate_via_windows_ocr(
    goal: &str,
    img: &image::DynamicImage,
) -> Result<Option<GroundingMatch>, String> {
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;

    let started = Instant::now();
    let screen_w = img.width() as i64;
    let screen_h = img.height() as i64;
    if screen_w <= 0 || screen_h <= 0 {
        return Ok(None);
    }

    // Downscale high-DPI screens (e.g. 2520x1680) to max 1280px before OCR (~3x faster)
    // and map detected bounding boxes back to native screen pixel coordinates.
    const OCR_MAX_SIDE: u32 = 1280;
    let max_dim = img.width().max(img.height());
    let (ocr_img, scale_x, scale_y) = if max_dim > OCR_MAX_SIDE {
        let ratio = OCR_MAX_SIDE as f64 / max_dim as f64;
        let tw = ((img.width() as f64 * ratio).round() as u32).max(1);
        let th = ((img.height() as f64 * ratio).round() as u32).max(1);
        let resized = img.resize_exact(tw, th, image::imageops::FilterType::Triangle);
        (
            resized,
            screen_w as f64 / tw as f64,
            screen_h as f64 / th as f64,
        )
    } else {
        (img.clone(), 1.0_f64, 1.0_f64)
    };

    let ocr_w = ocr_img.width() as i32;
    let ocr_h = ocr_img.height() as i32;
    let rgba = ocr_img.to_rgba8();
    let raw_bytes = rgba.as_raw();

    let writer = DataWriter::new().map_err(|e| format!("WinRT DataWriter::new failed: {e}"))?;
    writer
        .WriteBytes(raw_bytes)
        .map_err(|e| format!("WinRT DataWriter::WriteBytes failed: {e}"))?;
    let buffer = writer
        .DetachBuffer()
        .map_err(|e| format!("WinRT DataWriter::DetachBuffer failed: {e}"))?;
    let bitmap =
        SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Rgba8, ocr_w, ocr_h)
            .map_err(|e| format!("WinRT SoftwareBitmap::CreateCopyFromBuffer failed: {e}"))?;

    let has_cyrillic = goal.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));

    // Order languages so the most likely script runs first; only run the fallback
    // language if the first pass doesn't hit threshold.
    let lang_order: [&str; 2] = if has_cyrillic {
        ["ru", "en-US"]
    } else {
        ["en-US", "ru"]
    };

    let mut best_match: Option<GroundingMatch> = None;

    for lang_tag in lang_order {
        let engine = Language::CreateLanguage(&HSTRING::from(lang_tag))
            .ok()
            .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang).ok())
            .or_else(|| OcrEngine::TryCreateFromUserProfileLanguages().ok());

        let Some(engine) = engine else {
            continue;
        };

        let result = match engine.RecognizeAsync(&bitmap).and_then(|op| op.get()) {
            Ok(r) => r,
            Err(_) => continue,
        };

        let candidates = extract_ocr_candidates(&result);
        for cand in candidates {
            let cx = (((cand.x as f64) + (cand.width as f64) * 0.5) * scale_x).round() as i64;
            let cy = (((cand.y as f64) + (cand.height as f64) * 0.5) * scale_y).round() as i64;
            let score = score_grounding_candidate(goal, &cand.text, cx, cy, screen_w, screen_h);
            if score >= OCR_MATCH_THRESHOLD {
                let replace = best_match.as_ref().is_none_or(|cur| score > cur.score);
                if replace {
                    best_match = Some(GroundingMatch {
                        text: cand.text,
                        x: cx,
                        y: cy,
                        score,
                        ocr_ms: started.elapsed().as_millis() as u64,
                        screen_w,
                        screen_h,
                    });
                }
            }
        }

        // If first language pass already found a strong match, skip the second pass!
        if best_match.as_ref().is_some_and(|m| m.score >= 0.72) {
            break;
        }
    }

    if let Some(ref mut m) = best_match {
        m.ocr_ms = started.elapsed().as_millis() as u64;
    }
    Ok(best_match)
}

/// Fast WinRT OCR pass returning line-level `(text, x_0_1000, y_0_1000)` anchors directly
/// from an already-downscaled screen image (e.g. 1024x680) in ~60-120 ms.
/// When `goal` is provided, lines matching goal tokens are prioritized first so dense UIs
/// (like Telegram chat lists or web pages) never crowd out target menu/button labels.
pub fn extract_ocr_lines_norm1000(
    img: &image::DynamicImage,
    max_lines: usize,
    prefer_cyrillic: bool,
    goal: &str,
) -> Vec<(String, i64, i64)> {
    #[cfg(windows)]
    {
        extract_ocr_lines_norm1000_windows(img, max_lines, prefer_cyrillic, goal)
    }
    #[cfg(not(windows))]
    {
        let _ = (img, max_lines, prefer_cyrillic, goal);
        Vec::new()
    }
}

#[cfg(windows)]
fn cached_ocr_engine(lang_tag: &'static str) -> Option<windows::Media::Ocr::OcrEngine> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Media::Ocr::OcrEngine;

    thread_local! {
        static CACHE: RefCell<HashMap<&'static str, Option<OcrEngine>>> =
            RefCell::new(HashMap::new());
    }

    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(entry) = map.get(lang_tag) {
            return entry.clone();
        }
        let engine = Language::CreateLanguage(&HSTRING::from(lang_tag))
            .ok()
            .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang).ok())
            .or_else(|| OcrEngine::TryCreateFromUserProfileLanguages().ok());
        map.insert(lang_tag, engine.clone());
        engine
    })
}

#[cfg(windows)]
fn extract_ocr_lines_norm1000_windows(
    img: &image::DynamicImage,
    max_lines: usize,
    prefer_cyrillic: bool,
    goal: &str,
) -> Vec<(String, i64, i64)> {
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Storage::Streams::DataWriter;

    let w = img.width() as f64;
    let h = img.height() as f64;
    if w <= 1.0 || h <= 1.0 || max_lines == 0 {
        return Vec::new();
    }

    let raw_bytes: std::borrow::Cow<'_, [u8]> = if let Some(rgba) = img.as_rgba8() {
        std::borrow::Cow::Borrowed(rgba.as_raw())
    } else {
        std::borrow::Cow::Owned(img.to_rgba8().into_raw())
    };
    let Ok(writer) = DataWriter::new() else {
        return Vec::new();
    };
    if writer.WriteBytes(&raw_bytes).is_err() {
        return Vec::new();
    }
    let Ok(buffer) = writer.DetachBuffer() else {
        return Vec::new();
    };
    let Ok(bitmap) = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Rgba8,
        img.width() as i32,
        img.height() as i32,
    ) else {
        return Vec::new();
    };

    let lang_tag = if prefer_cyrillic { "ru" } else { "en-US" };
    let engine = cached_ocr_engine(lang_tag);
    let Some(engine) = engine else {
        return Vec::new();
    };
    let Ok(result) = engine.RecognizeAsync(&bitmap).and_then(|op| op.get()) else {
        return Vec::new();
    };
    let Ok(lines) = result.Lines() else {
        return Vec::new();
    };

    let goal_tokens: Vec<String> = extract_core_tokens(&normalize_text(goal))
        .into_iter()
        .filter(|t| t.chars().count() >= 3)
        .collect();

    let mut all_lines: Vec<(u8, String, i64, i64)> = Vec::new();
    let count = lines.Size().unwrap_or(0);
    for li in 0..count {
        let Ok(line) = lines.GetAt(li) else {
            continue;
        };
        let Ok(words) = line.Words() else {
            continue;
        };
        let wc = words.Size().unwrap_or(0);
        if wc == 0 {
            continue;
        }
        let mut text = String::new();
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for wi in 0..wc {
            let Ok(word) = words.GetAt(wi) else {
                continue;
            };
            let Ok(wt) = word.Text() else {
                continue;
            };
            let s = wt.to_string();
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rect) = word.BoundingRect() {
                min_x = min_x.min(rect.X);
                min_y = min_y.min(rect.Y);
                max_x = max_x.max(rect.X + rect.Width);
                max_y = max_y.max(rect.Y + rect.Height);
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(trimmed);
        }
        let clean = text.trim();
        let char_len = clean.chars().count();
        if !(2..=42).contains(&char_len) || min_x >= max_x {
            continue;
        }
        let cx = ((min_x + max_x) as f64 * 0.5 / w * 1000.0).round() as i64;
        let cy = ((min_y + max_y) as f64 * 0.5 / h * 1000.0).round() as i64;

        let norm = normalize_text(clean);
        let priority = if !goal_tokens.is_empty()
            && goal_tokens.iter().any(|gt| {
                norm.split_whitespace()
                    .any(|lt| token_similarity(gt, lt) >= 0.84)
            }) {
            0u8
        } else if char_len <= 24 {
            1u8
        } else {
            2u8
        };
        all_lines.push((
            priority,
            clean.to_string(),
            cx.clamp(0, 1000),
            cy.clamp(0, 1000),
        ));
    }

    all_lines.sort_by_key(|(prio, _, _, _)| *prio);
    all_lines
        .into_iter()
        .take(max_lines)
        .map(|(_, text, x, y)| (text, x, y))
        .collect()
}

#[cfg(windows)]
fn extract_ocr_candidates(result: &windows::Media::Ocr::OcrResult) -> Vec<OcrCandidate> {
    let mut out = Vec::new();
    let Ok(lines) = result.Lines() else {
        return out;
    };
    let line_count = lines.Size().unwrap_or(0);
    for li in 0..line_count {
        let Ok(line) = lines.GetAt(li) else {
            continue;
        };
        let Ok(words) = line.Words() else {
            continue;
        };
        let word_count = words.Size().unwrap_or(0);
        if word_count == 0 {
            continue;
        }

        let mut word_items: Vec<(String, f32, f32, f32, f32)> =
            Vec::with_capacity(word_count as usize);
        for wi in 0..word_count {
            if let Ok(w) = words.GetAt(wi) {
                let text = w.Text().map(|s| s.to_string()).unwrap_or_default();
                if let Ok(r) = w.BoundingRect() {
                    if !text.trim().is_empty() && r.Width > 0.0 && r.Height > 0.0 {
                        word_items.push((text, r.X, r.Y, r.X + r.Width, r.Y + r.Height));
                    }
                }
            }
        }

        let n = word_items.len();
        if n == 0 {
            continue;
        }

        // Emit single words + 2..=4 word sliding windows (exact button/link labels).
        for start in 0..n {
            let max_end = (start + 4).min(n);
            let mut phrase = String::new();
            let mut min_x = f32::MAX;
            let mut min_y = f32::MAX;
            let mut max_x = f32::MIN;
            let mut max_y = f32::MIN;
            for (wt, x0, y0, x1, y1) in &word_items[start..max_end] {
                if !phrase.is_empty() {
                    phrase.push(' ');
                }
                phrase.push_str(wt);
                min_x = min_x.min(*x0);
                min_y = min_y.min(*y0);
                max_x = max_x.max(*x1);
                max_y = max_y.max(*y1);
                out.push(OcrCandidate {
                    text: phrase.clone(),
                    x: min_x.round() as i64,
                    y: min_y.round() as i64,
                    width: (max_x - min_x).round().max(1.0) as i64,
                    height: (max_y - min_y).round().max(1.0) as i64,
                });
            }
        }

        // Also emit full line if longer than 4 words.
        if n > 4 {
            let line_text = line.Text().map(|s| s.to_string()).unwrap_or_default();
            let min_x = word_items.iter().map(|w| w.1).fold(f32::MAX, f32::min);
            let min_y = word_items.iter().map(|w| w.2).fold(f32::MAX, f32::min);
            let max_x = word_items.iter().map(|w| w.3).fold(f32::MIN, f32::max);
            let max_y = word_items.iter().map(|w| w.4).fold(f32::MIN, f32::max);
            out.push(OcrCandidate {
                text: line_text,
                x: min_x.round() as i64,
                y: min_y.round() as i64,
                width: (max_x - min_x).round().max(1.0) as i64,
                height: (max_y - min_y).round().max(1.0) as i64,
            });
        }
    }
    out
}

/// Strip leading imperative verbs ("открой ", "нажми ", "click ", etc.) so UIA `query`
/// matches the actual control label (e.g. "открой Bluetooth" -> "Bluetooth").
pub fn strip_leading_action_verb(goal: &str) -> &str {
    let trimmed = goal.trim();
    let lower = trimmed.to_lowercase();
    for prefix in [
        "открой ",
        "нажми на ",
        "нажми ",
        "кликни на ",
        "кликни ",
        "выбери ",
        "перейди в ",
        "перейди ",
        "зайди в ",
        "зайди ",
        "проверь ",
        "click on ",
        "click ",
        "tap on ",
        "tap ",
        "open ",
        "press ",
        "select ",
        "go to ",
        "switch to ",
    ] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim();
        }
    }
    trimmed
}

/// Returns true if an `act` goal is a straightforward single-target click/open request
/// safe to satisfy via Tier-0 (UIA) or Tier-1 (OCR) without waking up a VLM.
pub fn is_simple_click_goal(goal: &str) -> bool {
    let lower = goal.to_lowercase();
    let multi_or_non_click = [
        " and ",
        " then ",
        " after ",
        " type ",
        " enter ",
        " write ",
        " scroll ",
        " drag ",
        " wait ",
        " press ",
        " hotkey",
        " ctrl",
        " alt",
        " shift",
        " shortcut",
        " и затем ",
        " и потом ",
        " и нажми ",
        " и кликни ",
        " и введи ",
        " затем ",
        " потом ",
        " после ",
        " введи",
        " напиши",
        " прокрут",
        " скролл",
        " перетащ",
        " подожд",
        " проверь",
        " найди и ",
        " открой и ",
    ];
    if multi_or_non_click.iter().any(|k| lower.contains(k)) {
        return false;
    }
    let click_verbs = [
        "click",
        "tap",
        "open ",
        "select ",
        "press ",
        "go to ",
        "switch to ",
        "нажми",
        "кликни",
        "открой ",
        "выбери ",
        "перейди ",
        "зайди ",
        "проверь ",
    ];
    click_verbs.iter().any(|v| lower.contains(v))
}

/// Returns true if a goal mentions a potentially destructive action (requires VLM/confirmation).
pub fn is_destructive_goal(goal: &str) -> bool {
    let lower = goal.to_lowercase();
    let danger = [
        "delete",
        "remove",
        "erase",
        "format",
        "buy",
        "purchase",
        "pay",
        "checkout",
        "submit",
        "send",
        "uninstall",
        "reset",
        "shutdown",
        "restart",
        "удал",
        "сотр",
        "формат",
        "куп",
        "оплат",
        "отправ",
        "сброс",
        "выключ",
        "перезагруз",
    ];
    danger.iter().any(|d| lower.contains(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_search_orders_button_above_context_words() {
        let goal = "blue Search Orders button on Flipkart";
        let s_btn = score_grounding_candidate(goal, "Search Orders", 1200, 180, 1920, 1280);
        let s_brand = score_grounding_candidate(goal, "Flipkart", 100, 40, 1920, 1280);
        let s_other = score_grounding_candidate(goal, "My Orders", 150, 100, 1920, 1280);
        assert!(
            s_btn > 0.75,
            "expected high score for Search Orders, got {s_btn}"
        );
        assert!(
            s_btn > s_brand,
            "Search Orders ({s_btn}) should beat Flipkart ({s_brand})"
        );
        assert!(
            s_btn > s_other,
            "Search Orders ({s_btn}) should beat My Orders ({s_other})"
        );
    }

    #[test]
    fn spatial_hint_prefers_top_left_logo() {
        let goal = "Flipkart logo at top left";
        let top_left = score_grounding_candidate(goal, "Flipkart", 120, 50, 1920, 1280);
        let bottom_right = score_grounding_candidate(goal, "Flipkart", 1700, 1100, 1920, 1280);
        assert!(
            top_left > bottom_right,
            "top_left={top_left} vs bottom_right={bottom_right}"
        );
        assert!(top_left >= 0.90, "expected >=0.90, got {top_left}");
    }

    #[test]
    fn bilingual_russian_goal_matches_english_ui() {
        let goal = "синяя кнопка поиска заказов";
        let score = score_grounding_candidate(goal, "Search Orders", 1100, 180, 1920, 1280);
        assert!(
            score >= 0.75,
            "expected bilingual match >=0.75, got {score}"
        );
    }

    #[test]
    fn tolerates_single_ocr_typo() {
        let goal = "Search Orders button";
        let score = score_grounding_candidate(goal, "Search 0rders", 1100, 180, 1920, 1280);
        assert!(
            score >= 0.75,
            "expected OCR typo tolerance >=0.75, got {score}"
        );
    }
}
