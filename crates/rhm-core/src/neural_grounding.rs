//! Tier-1.5 non-LLM neural visual grounding: OmniParser `icon_detect` (YOLOv8)
//! + quantized `CLIP ViT-B/32` via ONNX Runtime (`ort` dynamic loading).
//!
//! Decides WHERE to click for textless icons, avatars, buttons, and visual controls
//! in ~150-400 ms on CPU/iGPU without waking up any local VLM (`llama-server`).

#[cfg(not(feature = "neural-grounding"))]
use image::DynamicImage;

#[derive(Debug, Clone)]
pub struct DetectedBox {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub conf: f32,
}

#[derive(Debug, Clone)]
pub struct NeuralGroundingMatch {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub score: f64,
    pub raw_sim: f64,
    pub margin: f64,
    pub clip_prompt: String,
    pub yolo_conf: f64,
    pub yolo_ms: u64,
    pub clip_ms: u64,
    pub boxes_detected: usize,
    pub provider: &'static str,
    pub screen_w: i64,
    pub screen_h: i64,
}

#[cfg(feature = "neural-grounding")]
pub use imp::{locate_in_image, locate_via_neural_classifier};

#[cfg(feature = "neural-grounding")]
mod imp {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    use image::imageops::FilterType;
    use image::DynamicImage;
    use ort::session::Session;
    use ort::value::Tensor;

    use super::{DetectedBox, NeuralGroundingMatch};

    /// Minimum raw cosine similarity (CLIP ViT-B/32) required to accept a candidate.
    const MIN_CLIP_RAW_SIM: f64 = 0.27;
    /// Minimum top1 - top2 cosine similarity gap required when >= 2 candidates exist,
    /// preventing blind argmax clicks on bright taskbar/desktop icons when the target is absent.
    const MIN_CLIP_MARGIN: f64 = 0.015;

    struct ClipTokenizer {
        vocab: HashMap<String, i64>,
        bos_id: i64,
        eos_id: i64,
    }

    impl ClipTokenizer {
        fn load(vocab_path: &std::path::Path) -> Result<Self, String> {
            let raw = std::fs::read_to_string(vocab_path)
                .map_err(|e| format!("failed to read CLIP vocab.json: {e}"))?;
            let vocab: HashMap<String, i64> = serde_json::from_str(&raw)
                .map_err(|e| format!("failed to parse CLIP vocab.json: {e}"))?;
            let bos_id = *vocab.get("<|startoftext|>").unwrap_or(&49406);
            let eos_id = *vocab.get("<|endoftext|>").unwrap_or(&49407);
            Ok(Self {
                vocab,
                bos_id,
                eos_id,
            })
        }

        /// Lightweight greedy word/subword CLIP tokenizer (covers all common UI English prompts
        /// with zero external C++ tokenizer crate overhead).
        fn encode(&self, text: &str) -> Vec<i64> {
            let mut ids = Vec::with_capacity(77);
            ids.push(self.bos_id);
            let cleaned: String = text
                .to_lowercase()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c.is_ascii_whitespace() {
                        c
                    } else {
                        ' '
                    }
                })
                .collect();

            for word in cleaned.split_whitespace() {
                if ids.len() >= 76 {
                    break;
                }
                let end_word = format!("{word}</w>");
                if let Some(&id) = self.vocab.get(&end_word) {
                    ids.push(id);
                    continue;
                }
                // Greedy longest-prefix subword fallback.
                let bytes = word.as_bytes();
                let mut pos = 0;
                while pos < bytes.len() && ids.len() < 76 {
                    let mut matched = false;
                    for end in (pos + 1..=bytes.len()).rev() {
                        let slice = &word[pos..end];
                        let key = if end == bytes.len() {
                            format!("{slice}</w>")
                        } else {
                            slice.to_string()
                        };
                        if let Some(&id) = self.vocab.get(&key) {
                            ids.push(id);
                            pos = end;
                            matched = true;
                            break;
                        }
                    }
                    if !matched {
                        pos += 1;
                    }
                }
            }
            ids.push(self.eos_id);
            ids
        }
    }

    struct NeuralEngine {
        yolo: Session,
        clip_vision: Session,
        clip_text: Session,
        tokenizer: ClipTokenizer,
        provider: &'static str,
    }

    static ENGINE: OnceLock<Result<Mutex<NeuralEngine>, String>> = OnceLock::new();

    fn tier15_models_dir() -> PathBuf {
        crate::gui_agent::models_storage_dir().join("tier15")
    }

    fn find_onnxruntime_dll() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("RHM_ONNXRUNTIME_DLL") {
            let pb = PathBuf::from(p.trim());
            if pb.is_file() {
                return Some(pb);
            }
        }
        let rhm_dll = crate::gui_agent::config_dir()
            .join("runtimes")
            .join("onnx")
            .join("onnxruntime.dll");
        if rhm_dll.is_file() {
            return Some(rhm_dll);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let local = dir.join("onnxruntime.dll");
                if local.is_file() {
                    return Some(local);
                }
            }
        }
        #[cfg(windows)]
        {
            if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
                for py_ver in ["Python313", "Python312", "Python311", "Python310"] {
                    let cand = PathBuf::from(&local_app)
                        .join("Programs")
                        .join("Python")
                        .join(py_ver)
                        .join("Lib")
                        .join("site-packages")
                        .join("onnxruntime")
                        .join("capi")
                        .join("onnxruntime.dll");
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
        None
    }

    fn get_engine() -> Result<&'static Mutex<NeuralEngine>, String> {
        let res = ENGINE.get_or_init(|| {
            let dll = find_onnxruntime_dll()
                .ok_or_else(|| "onnxruntime.dll not found on host".to_string())?;
            let env = ort::init_from(dll)
                .map_err(|e| format!("ort::init_from failed: {e}"))?
                .build()
                .map_err(|e| format!("ort environment build failed: {e}"))?;

            let dir = tier15_models_dir();
            let yolo_path = dir.join("icon_detect.onnx");
            let vision_path = dir.join("clip_vision_q8.onnx");
            let text_path = dir.join("clip_text_q8.onnx");
            let vocab_path = dir.join("vocab.json");

            for p in [&yolo_path, &vision_path, &text_path, &vocab_path] {
                if !p.is_file() {
                    return Err(format!("Tier-1.5 model file missing: {}", p.display()));
                }
            }

            let mut provider: &'static str = "cpu";
            #[cfg(windows)]
            let use_dml = std::env::var("RHM_NEURAL_DIRECTML")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

            let yolo = {
                #[cfg(windows)]
                let try_dml = if use_dml {
                    Session::builder(&env)
                        .and_then(|b| {
                            Ok(b.with_execution_providers([ort::ep::DirectML::default().build()])?)
                        })
                        .and_then(|mut b| b.commit_from_file(&yolo_path))
                } else {
                    Err(ort::Error::new("directml disabled by default"))
                };
                #[cfg(not(windows))]
                let try_dml: Result<Session, ort::Error> = Err(ort::Error::new("no directml"));

                match try_dml {
                    Ok(s) => {
                        provider = "directml";
                        s
                    }
                    Err(_) => Session::builder(&env)
                        .map_err(|e| format!("ort yolo builder: {e}"))?
                        .with_intra_threads(4)
                        .map_err(|e| format!("ort yolo threads: {e}"))?
                        .commit_from_file(&yolo_path)
                        .map_err(|e| format!("ort load icon_detect.onnx: {e}"))?,
                }
            };

            let clip_vision = {
                #[cfg(windows)]
                let try_dml = if provider == "directml" {
                    Session::builder(&env)
                        .and_then(|b| {
                            Ok(b.with_execution_providers([ort::ep::DirectML::default().build()])?)
                        })
                        .and_then(|mut b| b.commit_from_file(&vision_path))
                } else {
                    Err(ort::Error::new("skip dml"))
                };
                #[cfg(not(windows))]
                let try_dml: Result<Session, ort::Error> = Err(ort::Error::new("no directml"));

                match try_dml {
                    Ok(s) => s,
                    Err(_) => {
                        if provider == "directml" {
                            provider = "directml+cpu";
                        }
                        Session::builder(&env)
                            .map_err(|e| format!("ort clip_vision builder: {e}"))?
                            .with_intra_threads(4)
                            .map_err(|e| format!("ort clip_vision threads: {e}"))?
                            .commit_from_file(&vision_path)
                            .map_err(|e| format!("ort load clip_vision_q8.onnx: {e}"))?
                    }
                }
            };

            let clip_text = Session::builder(&env)
                .map_err(|e| format!("ort clip_text builder: {e}"))?
                .with_intra_threads(2)
                .map_err(|e| format!("ort clip_text threads: {e}"))?
                .commit_from_file(&text_path)
                .map_err(|e| format!("ort load clip_text_q8.onnx: {e}"))?;

            let tokenizer = ClipTokenizer::load(&vocab_path)?;

            Ok(Mutex::new(NeuralEngine {
                yolo,
                clip_vision,
                clip_text,
                tokenizer,
                provider,
            }))
        });

        res.as_ref().map_err(Clone::clone)
    }

    /// Translate common Russian UI words to English so English CLIP ViT-B/32 scores Russian goals accurately.
    /// Returns `None` when no translatable ASCII/English target token remains (preventing `ClipTokenizer`
    /// from stripping all Cyrillic and sending a bare `"UI icon or button"` prompt that clicks random icons).
    fn normalize_goal_for_clip(goal: &str) -> Option<String> {
        let mut words: Vec<String> = Vec::new();
        let mut untranslated_cyrillic = 0usize;
        let mut spatial_only_count = 0usize;

        for raw in goal.split_whitespace() {
            let lower = raw
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            if lower.is_empty() {
                continue;
            }
            let mapped = match lower.as_str() {
                "лупа" | "поиск" | "поиска" | "найти" => {
                    "magnifying glass search icon"
                }
                "корзина" | "корзину" => "shopping cart icon",
                "шестеренка" | "шестерёнка" | "настройки" | "настроек" | "параметры" => {
                    "gear settings icon"
                }
                "крестик" | "закрыть" => "close x button",
                "свернуть" => "minimize minus button",
                "развернуть" => "maximize square button",
                "меню" | "гамбургер" => "hamburger menu icon",
                "профиль" | "аватар" | "аватарка" | "аккаунт" => {
                    "user profile avatar icon"
                }
                "назад" | "стрелка" => "back arrow button",
                "вперед" | "вперёд" => "forward arrow button",
                "обновить" | "перезагрузить" => "refresh reload arrow icon",
                "плюс" | "добавить" | "новая" => "plus add new tab button",
                "вкладка" | "вкладку" => "tab",
                "дом" | "домой" | "главная" => "home house icon",
                "отправить" => "send arrow button",
                "микрофон" => "microphone icon",
                "скрепка" | "прикрепить" | "файл" => {
                    "paperclip attach file icon"
                }
                "скачать" | "загрузить" => "download arrow icon",
                "звезда" | "избранное" | "закладка" => "star bookmark icon",
                "уведомления" | "уведомление" | "колокольчик" => {
                    "bell notification icon"
                }
                "звук" | "громкость" | "динамик" => "volume speaker icon",
                "вайфай" | "сеть" | "интернет" => "wifi network signal icon",
                "блютуз" => "bluetooth icon",
                "батарея" | "аккумулятор" | "заряд" => "battery icon",
                "камера" => "camera icon",
                "папка" | "проводник" => "folder file explorer icon",
                "печать" | "принтер" => "printer icon",
                "замок" | "безопасность" | "щит" => "shield lock security icon",
                "пауза" => "pause button",
                "воспроизвести" | "плей" => "play triangle button",
                "удалить" | "мусорка" => "trash delete icon",
                "поделиться" => "share icon",
                "копировать" => "copy icon",
                "пуск" | "старт" => "windows start button logo",
                "кнопка" | "кнопку" | "иконка" | "иконку" | "значок" | "ярлык" | "нажми"
                | "кликни" | "открой" | "выбери" | "перейди" | "включи" | "выключи" | "и" | "в"
                | "на" | "по" | "с" | "для" | "из" | "к" | "от" | "у" => "",
                "сверху" | "вверху" | "верхний" | "верхняя" => {
                    spatial_only_count += 1;
                    "top"
                }
                "снизу" | "внизу" | "нижний" | "нижняя" => {
                    spatial_only_count += 1;
                    "bottom"
                }
                "слева" | "левый" | "левая" => {
                    spatial_only_count += 1;
                    "left"
                }
                "справа" | "правый" | "правая" => {
                    spatial_only_count += 1;
                    "right"
                }
                other => {
                    if other.is_ascii() && other.chars().any(|c| c.is_ascii_alphanumeric()) {
                        other
                    } else {
                        untranslated_cyrillic += 1;
                        ""
                    }
                }
            };
            if !mapped.is_empty() {
                words.push(mapped.to_string());
            }
        }

        let meaningful_words = words.len().saturating_sub(spatial_only_count);
        if meaningful_words == 0 {
            return None;
        }
        // Avoid hallucinating icon matches on long untranslated Russian text labels
        // that belong to UIA/OCR (e.g. "Проверить наличие обновлений").
        if untranslated_cyrillic >= 2 {
            return None;
        }

        Some(format!("UI icon or button: {}", words.join(" ")))
    }

    /// Run Tier-1.5 neural grounding (OmniParser YOLO + CLIP ViT-B/32) on the live screen.
    pub fn locate_via_neural_classifier(
        goal: &str,
    ) -> Result<Option<NeuralGroundingMatch>, String> {
        let img = crate::media::capture_primary_screen_image()?;
        locate_in_image(goal, &img)
    }

    /// Run Tier-1.5 neural grounding on an already-captured image (also usable in unit/offline tests).
    pub fn locate_in_image(
        goal: &str,
        img: &DynamicImage,
    ) -> Result<Option<NeuralGroundingMatch>, String> {
        // Reject goals with no translatable target tokens BEFORE running YOLO/CLIP (0 ms).
        let Some(clip_prompt) = normalize_goal_for_clip(goal) else {
            return Ok(None);
        };

        let engine_mutex = get_engine()?;
        let mut engine = engine_mutex
            .lock()
            .map_err(|_| "neural grounding engine mutex poisoned".to_string())?;

        let screen_w = img.width() as i64;
        let screen_h = img.height() as i64;
        if screen_w <= 0 || screen_h <= 0 {
            return Ok(None);
        }

        // --- Stage A: OmniParser YOLOv8 icon_detect (640x640 letterboxed) ---
        let t_yolo = Instant::now();
        let (yolo_input, scale, pad_x, pad_y) = preprocess_yolo(img, 640);
        let yolo_tensor = Tensor::from_array(([1usize, 3, 640, 640], yolo_input))
            .map_err(|e| format!("yolo tensor: {e}"))?;
        let yolo_outputs = engine
            .yolo
            .run(ort::inputs!["images" => yolo_tensor])
            .map_err(|e| format!("yolo run: {e}"))?;
        let (yolo_shape, yolo_data) = yolo_outputs["output0"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("yolo extract: {e}"))?;
        let boxes = postprocess_yolo(
            yolo_shape,
            yolo_data,
            scale,
            pad_x,
            pad_y,
            screen_w as f32,
            screen_h as f32,
        );
        drop(yolo_outputs);
        let yolo_ms = t_yolo.elapsed().as_millis() as u64;

        if boxes.is_empty() {
            return Ok(None);
        }

        // Keep top 28 highest-confidence UI elements for fast batched CLIP scoring.
        let candidates: Vec<DetectedBox> = boxes.into_iter().take(28).collect();
        let boxes_detected = candidates.len();

        // --- Stage B: CLIP ViT-B/32 (Text + Batched Vision Crops) ---
        let t_clip = Instant::now();
        let token_ids = engine.tokenizer.encode(&clip_prompt);
        let seq_len = token_ids.len();
        let text_tensor = Tensor::from_array(([1usize, seq_len], token_ids))
            .map_err(|e| format!("clip text tensor: {e}"))?;
        let text_outputs = engine
            .clip_text
            .run(ort::inputs!["input_ids" => text_tensor])
            .map_err(|e| format!("clip text run: {e}"))?;
        let (_, text_data) = text_outputs["text_embeds"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("clip text extract: {e}"))?;
        let text_emb = l2_normalize(text_data);
        drop(text_outputs);

        // Build batched [N, 3, 224, 224] tensor of cropped UI elements.
        let n = candidates.len();
        let mut batch_pixels = Vec::with_capacity(n * 3 * 224 * 224);
        for b in &candidates {
            append_clip_crop(img, b, &mut batch_pixels);
        }
        let vision_tensor = Tensor::from_array(([n, 3usize, 224, 224], batch_pixels))
            .map_err(|e| format!("clip vision tensor: {e}"))?;
        let vision_outputs = engine
            .clip_vision
            .run(ort::inputs!["pixel_values" => vision_tensor])
            .map_err(|e| format!("clip vision run: {e}"))?;
        let (_, vision_data) = vision_outputs["image_embeds"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("clip vision extract: {e}"))?;

        let emb_dim = text_emb.len();
        let spatial_hints = extract_spatial_flags(goal);

        let mut best_idx = 0usize;
        let mut best_score = f64::NEG_INFINITY;
        let mut best_raw_sim = f64::NEG_INFINITY;
        let mut second_raw_sim = f64::NEG_INFINITY;
        let mut scored_count = 0usize;

        for (idx, b) in candidates.iter().enumerate() {
            let start = idx * emb_dim;
            let end = start + emb_dim;
            if end > vision_data.len() {
                break;
            }
            let img_emb = l2_normalize(&vision_data[start..end]);
            let cos_sim: f64 = img_emb
                .iter()
                .zip(text_emb.iter())
                .map(|(a, c)| (*a as f64) * (*c as f64))
                .sum();
            scored_count += 1;
            let cx = ((b.x1 + b.x2) * 0.5) as f64 / (screen_w as f64);
            let cy = ((b.y1 + b.y2) * 0.5) as f64 / (screen_h as f64);
            let spatial_bonus = spatial_adjustment(&spatial_hints, cx, cy);
            let total = cos_sim + spatial_bonus;
            if total > best_score {
                if best_raw_sim.is_finite() && best_raw_sim > second_raw_sim {
                    second_raw_sim = best_raw_sim;
                }
                best_score = total;
                best_raw_sim = cos_sim;
                best_idx = idx;
            } else if cos_sim > second_raw_sim {
                second_raw_sim = cos_sim;
            }
        }
        drop(vision_outputs);
        let clip_ms = t_clip.elapsed().as_millis() as u64;

        // Require both strong raw CLIP cosine similarity AND clear separation from the runner-up.
        let min_sim = std::env::var("RHM_NEURAL_MIN_SIM")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(MIN_CLIP_RAW_SIM);
        let min_margin = std::env::var("RHM_NEURAL_MIN_MARGIN")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(MIN_CLIP_MARGIN);
        let Some(margin) = accept_clip_candidate(
            best_raw_sim,
            second_raw_sim,
            scored_count,
            min_sim,
            min_margin,
        ) else {
            return Ok(None);
        };

        let win = &candidates[best_idx];
        let cx = ((win.x1 + win.x2) * 0.5).round() as i64;
        let cy = ((win.y1 + win.y2) * 0.5).round() as i64;
        let w = (win.x2 - win.x1).round().max(1.0) as i64;
        let h = (win.y2 - win.y1).round().max(1.0) as i64;

        Ok(Some(NeuralGroundingMatch {
            x: cx,
            y: cy,
            width: w,
            height: h,
            score: best_score,
            raw_sim: best_raw_sim,
            margin,
            clip_prompt,
            yolo_conf: win.conf as f64,
            yolo_ms,
            clip_ms,
            boxes_detected,
            provider: engine.provider,
            screen_w,
            screen_h,
        }))
    }

    fn preprocess_yolo(img: &DynamicImage, size: u32) -> (Vec<f32>, f32, f32, f32) {
        let w = img.width() as f32;
        let h = img.height() as f32;
        let scale = (size as f32 / w).min(size as f32 / h);
        let nw = (w * scale).round().max(1.0) as u32;
        let nh = (h * scale).round().max(1.0) as u32;
        let pad_x = ((size - nw) / 2) as f32;
        let pad_y = ((size - nh) / 2) as f32;

        let resized = img.resize_exact(nw, nh, FilterType::Triangle).to_rgb8();
        let s = size as usize;
        let plane = s * s;
        let mut data = vec![114.0_f32 / 255.0; 3 * plane];
        let px0 = pad_x as usize;
        let py0 = pad_y as usize;

        for y in 0..nh as usize {
            for x in 0..nw as usize {
                let p = resized.get_pixel(x as u32, y as u32);
                let idx = (y + py0) * s + (x + px0);
                data[idx] = p[0] as f32 / 255.0;
                data[plane + idx] = p[1] as f32 / 255.0;
                data[2 * plane + idx] = p[2] as f32 / 255.0;
            }
        }
        (data, scale, pad_x, pad_y)
    }

    fn postprocess_yolo(
        shape: &[i64],
        data: &[f32],
        scale: f32,
        pad_x: f32,
        pad_y: f32,
        screen_w: f32,
        screen_h: f32,
    ) -> Vec<DetectedBox> {
        if shape.len() != 3 || shape[1] < 5 {
            return Vec::new();
        }
        let num_boxes = shape[2] as usize;
        let mut raw = Vec::new();
        for i in 0..num_boxes {
            let conf = data[4 * num_boxes + i];
            if conf < 0.12 {
                continue;
            }
            let cx = data[i];
            let cy = data[num_boxes + i];
            let bw = data[2 * num_boxes + i];
            let bh = data[3 * num_boxes + i];

            let x1 = ((cx - bw * 0.5 - pad_x) / scale).clamp(0.0, screen_w - 1.0);
            let y1 = ((cy - bh * 0.5 - pad_y) / scale).clamp(0.0, screen_h - 1.0);
            let x2 = ((cx + bw * 0.5 - pad_x) / scale).clamp(0.0, screen_w - 1.0);
            let y2 = ((cy + bh * 0.5 - pad_y) / scale).clamp(0.0, screen_h - 1.0);
            if (x2 - x1) < 12.0 || (y2 - y1) < 12.0 {
                continue;
            }
            raw.push(DetectedBox {
                x1,
                y1,
                x2,
                y2,
                conf,
            });
        }
        raw.sort_by(|a, b| b.conf.total_cmp(&a.conf));

        let mut kept: Vec<DetectedBox> = Vec::new();
        for cand in raw {
            if kept.iter().all(|k| box_iou(k, &cand) < 0.45) {
                kept.push(cand);
            }
        }
        kept
    }

    fn box_iou(a: &DetectedBox, b: &DetectedBox) -> f32 {
        let ix1 = a.x1.max(b.x1);
        let iy1 = a.y1.max(b.y1);
        let ix2 = a.x2.min(b.x2);
        let iy2 = a.y2.min(b.y2);
        let iw = (ix2 - ix1).max(0.0);
        let ih = (iy2 - iy1).max(0.0);
        let inter = iw * ih;
        if inter <= 0.0 {
            return 0.0;
        }
        let area_a = (a.x2 - a.x1).max(0.0) * (a.y2 - a.y1).max(0.0);
        let area_b = (b.x2 - b.x1).max(0.0) * (b.y2 - b.y1).max(0.0);
        inter / (area_a + area_b - inter).max(1e-6)
    }

    fn accept_clip_candidate(
        best_raw_sim: f64,
        second_raw_sim: f64,
        scored_count: usize,
        min_sim: f64,
        min_margin: f64,
    ) -> Option<f64> {
        if !best_raw_sim.is_finite() || scored_count == 0 {
            return None;
        }
        let margin = if scored_count >= 2 && second_raw_sim.is_finite() {
            (best_raw_sim - second_raw_sim).max(0.0)
        } else {
            1.0
        };
        if best_raw_sim < min_sim || (scored_count >= 2 && margin < min_margin) {
            return None;
        }
        Some(margin)
    }

    fn append_clip_crop(img: &DynamicImage, b: &DetectedBox, out: &mut Vec<f32>) {
        const MEAN: [f32; 3] = [0.48145466, 0.4578275, 0.40821073];
        const STD: [f32; 3] = [0.26862954, 0.2613026, 0.2757771];

        let margin = 8.0_f32;
        let x = (b.x1 - margin).max(0.0) as u32;
        let y = (b.y1 - margin).max(0.0) as u32;
        let x2 = (b.x2 + margin).min(img.width() as f32) as u32;
        let y2 = (b.y2 + margin).min(img.height() as f32) as u32;
        let w = x2.saturating_sub(x).max(1);
        let h = y2.saturating_sub(y).max(1);

        let crop = img
            .crop_imm(x, y, w, h)
            .resize_exact(224, 224, FilterType::Triangle)
            .to_rgb8();
        let plane = 224 * 224;
        let base = out.len();
        out.resize(base + 3 * plane, 0.0);
        for py in 0..224usize {
            for px in 0..224usize {
                let p = crop.get_pixel(px as u32, py as u32);
                let idx = py * 224 + px;
                out[base + idx] = (p[0] as f32 / 255.0 - MEAN[0]) / STD[0];
                out[base + plane + idx] = (p[1] as f32 / 255.0 - MEAN[1]) / STD[1];
                out[base + 2 * plane + idx] = (p[2] as f32 / 255.0 - MEAN[2]) / STD[2];
            }
        }
    }

    fn l2_normalize(v: &[f32]) -> Vec<f32> {
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.iter().map(|x| x / norm).collect()
    }

    #[derive(Default)]
    struct SpatialFlags {
        top: bool,
        bottom: bool,
        left: bool,
        right: bool,
    }

    fn extract_spatial_flags(goal: &str) -> SpatialFlags {
        let lower = goal.to_lowercase();
        let mut f = SpatialFlags::default();
        for tok in lower.split(|c: char| !c.is_alphanumeric()) {
            match tok {
                "top" | "upper" | "сверху" | "вверху" | "верхний" | "верхняя" => {
                    f.top = true
                }
                "bottom" | "lower" | "снизу" | "внизу" | "нижний" | "нижняя" => {
                    f.bottom = true
                }
                "left" | "слева" | "левый" | "левая" => f.left = true,
                "right" | "справа" | "правый" | "правая" => f.right = true,
                _ => {}
            }
        }
        f
    }

    fn spatial_adjustment(f: &SpatialFlags, nx: f64, ny: f64) -> f64 {
        let mut bonus = 0.0;
        if f.top {
            bonus += if ny < 0.35 { 0.03 } else { -0.03 };
        }
        if f.bottom {
            bonus += if ny > 0.65 { 0.03 } else { -0.03 };
        }
        if f.left {
            bonus += if nx < 0.38 { 0.03 } else { -0.03 };
        }
        if f.right {
            bonus += if nx > 0.62 { 0.03 } else { -0.03 };
        }
        bonus
    }

    #[cfg(feature = "neural-grounding")]
    #[cfg(test)]
    mod tests {
        use super::{
            accept_clip_candidate, normalize_goal_for_clip, MIN_CLIP_MARGIN, MIN_CLIP_RAW_SIM,
        };

        #[test]
        fn rejects_untranslated_cyrillic_phrases() {
            assert_eq!(
                normalize_goal_for_clip("нажми Проверить наличие обновлений"),
                None
            );
            assert_eq!(normalize_goal_for_clip("нажми Несуществующая кнопка"), None);
            assert_eq!(normalize_goal_for_clip("кликни справа"), None);
        }

        #[test]
        fn translates_known_icon_prompts() {
            assert_eq!(
                normalize_goal_for_clip("нажми лупа поиск").as_deref(),
                Some(
                    "UI icon or button: magnifying glass search icon magnifying glass search icon"
                )
            );
            assert_eq!(
                normalize_goal_for_clip("нажми шестеренка сверху").as_deref(),
                Some("UI icon or button: gear settings icon top")
            );
            assert_eq!(
                normalize_goal_for_clip("click Bluetooth icon").as_deref(),
                Some("UI icon or button: click bluetooth icon")
            );
        }

        #[test]
        fn clip_candidate_selection_enforces_similarity_and_margin() {
            // Below MIN_CLIP_RAW_SIM is rejected even with large margin.
            assert_eq!(
                accept_clip_candidate(
                    MIN_CLIP_RAW_SIM - 0.01,
                    0.10,
                    3,
                    MIN_CLIP_RAW_SIM,
                    MIN_CLIP_MARGIN
                ),
                None
            );

            // Margin smaller than MIN_CLIP_MARGIN (0.015) with >= 2 candidates is rejected.
            assert_eq!(
                accept_clip_candidate(0.32, 0.31, 4, MIN_CLIP_RAW_SIM, MIN_CLIP_MARGIN),
                None
            );

            // Margin >= MIN_CLIP_MARGIN with >= 2 candidates is accepted.
            let accepted = accept_clip_candidate(0.35, 0.30, 4, MIN_CLIP_RAW_SIM, MIN_CLIP_MARGIN)
                .expect("should accept candidate with clear margin");
            assert!((accepted - 0.05).abs() < 1e-9);

            // Single candidate above MIN_CLIP_RAW_SIM is accepted with margin 1.0.
            assert_eq!(
                accept_clip_candidate(
                    0.30,
                    f64::NEG_INFINITY,
                    1,
                    MIN_CLIP_RAW_SIM,
                    MIN_CLIP_MARGIN
                ),
                Some(1.0)
            );

            // Zero candidates or non-finite similarity is rejected.
            assert_eq!(
                accept_clip_candidate(0.40, 0.10, 0, MIN_CLIP_RAW_SIM, MIN_CLIP_MARGIN),
                None
            );
            assert_eq!(
                accept_clip_candidate(
                    f64::NEG_INFINITY,
                    0.10,
                    1,
                    MIN_CLIP_RAW_SIM,
                    MIN_CLIP_MARGIN
                ),
                None
            );
        }
    }
} // mod imp

#[cfg(not(feature = "neural-grounding"))]
pub fn locate_via_neural_classifier(_goal: &str) -> Result<Option<NeuralGroundingMatch>, String> {
    Ok(None)
}

#[cfg(not(feature = "neural-grounding"))]
pub fn locate_in_image(
    _goal: &str,
    _img: &DynamicImage,
) -> Result<Option<NeuralGroundingMatch>, String> {
    Ok(None)
}
