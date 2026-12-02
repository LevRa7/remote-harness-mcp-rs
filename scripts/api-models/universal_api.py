#!/usr/bin/env python3
"""Universal, zero-dependency Python 3.10+ CLI toolkit for AI model APIs.

Supports OpenAI-compatible, OpenCode, TypeSafe, and provider endpoints across:
  - models      : GET  /models
  - chat        : POST /chat/completions (text, multimodal image, SSE streaming)
  - decide      : POST /decisions or /systemone (noul, choice, score, box + assets)
  - embed       : POST /embeddings + pairwise cosine similarity
  - image       : POST /images/generations (auto-saves PNG from b64_json or URL)
  - transcribe  : POST /audio/transcriptions (pure-stdlib multipart/form-data)
  - tts         : POST /audio/speech (saves binary/base64/URL audio)
  - music       : POST /audio/music (configurable endpoint, sync or async poll)
  - video       : POST /videos (with optional async job polling and MP4 download)
"""

from __future__ import annotations

import argparse
import base64
import json
import math
import mimetypes
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path
from typing import Any

DEFAULT_BASE_URL = "https://opencode.ai/inference/go/v1"
DEFAULT_USER_AGENT = "remote-harness-mcp-cli/1.0"
DEFAULT_TIMEOUT = 180.0


class ApiError(RuntimeError):
    """Raised when an HTTP or API call fails."""

    def __init__(self, message: str, status: int | None = None, body: str = "") -> None:
        super().__init__(message)
        self.status = status
        self.body = body


def load_text_or_at_file(value: str) -> str:
    """Return literal text, or read UTF-8 file contents when prefixed with '@'."""
    if value.startswith("@") and len(value) > 1:
        return Path(value[1:]).expanduser().read_text(encoding="utf-8")
    return value


def load_json_or_at_file(value: str) -> Any:
    """Parse JSON from a raw string or an '@path/to/file.json' reference."""
    raw = load_text_or_at_file(value)
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise SystemExit(f"Invalid JSON input ({value}): {exc}") from exc


def resolve_base_url(cli_value: str | None) -> str:
    url = (cli_value or os.environ.get("API_BASE_URL") or DEFAULT_BASE_URL).strip()
    return url.rstrip("/")


def _extract_auth_token(entry: Any) -> str | None:
    if isinstance(entry, str) and entry.strip():
        return entry.strip()
    if isinstance(entry, dict):
        for key in ("key", "api_key", "apiKey", "token", "access_token", "access"):
            val = entry.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
    return None


def resolve_api_key(cli_value: str | None) -> str | None:
    if cli_value and cli_value.strip():
        return cli_value.strip()
    for env_name in ("OPENCODE_API_KEY", "OPENAI_API_KEY"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    auth_path = Path.home() / ".local" / "share" / "opencode" / "auth.json"
    if auth_path.is_file():
        try:
            data = json.loads(auth_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return None
        if isinstance(data, dict):
            for provider in ("opencode-go", "opencode"):
                token = _extract_auth_token(data.get(provider))
                if token:
                    return token
    return None


def parse_extra_headers(raw_headers: list[str] | None) -> dict[str, str]:
    headers: dict[str, str] = {}
    for item in raw_headers or []:
        if "=" in item:
            k, v = item.split("=", 1)
        elif ":" in item:
            k, v = item.split(":", 1)
        else:
            raise SystemExit(f"Invalid --header format (expected Key=Value): {item!r}")
        k, v = k.strip(), v.strip()
        if not k:
            raise SystemExit(f"Empty header name in: {item!r}")
        headers[k] = v
    return headers


def build_url(base_url: str, endpoint: str) -> str:
    if endpoint.startswith("http://") or endpoint.startswith("https://"):
        return endpoint
    ep = endpoint if endpoint.startswith("/") else f"/{endpoint}"
    return f"{base_url.rstrip('/')}{ep}"


def guess_mime_type(path: Path, default: str = "application/octet-stream") -> str:
    mime, _ = mimetypes.guess_type(str(path))
    return mime or default


def file_to_base64(path: Path) -> tuple[str, str]:
    data = path.read_bytes()
    mime = guess_mime_type(path)
    return base64.b64encode(data).decode("ascii"), mime


def encode_multipart_formdata(
    fields: list[tuple[str, str]],
    files: list[tuple[str, str, bytes, str]],
) -> tuple[bytes, str]:
    """Build a pure-stdlib multipart/form-data payload and Content-Type header."""
    boundary = f"----RemoteHarnessMCP{uuid.uuid4().hex}"
    chunks: list[bytes] = []
    crlf = b"\r\n"

    for name, value in fields:
        chunks.append(f"--{boundary}".encode("ascii") + crlf)
        chunks.append(
            f'Content-Disposition: form-data; name="{name}"'.encode("utf-8") + crlf + crlf
        )
        chunks.append(value.encode("utf-8") + crlf)

    for field_name, filename, content, content_type in files:
        safe_name = filename.replace('"', "_")
        chunks.append(f"--{boundary}".encode("ascii") + crlf)
        chunks.append(
            f'Content-Disposition: form-data; name="{field_name}"; filename="{safe_name}"'.encode(
                "utf-8"
            )
            + crlf
        )
        chunks.append(f"Content-Type: {content_type}".encode("ascii") + crlf + crlf)
        chunks.append(content + crlf)

    chunks.append(f"--{boundary}--".encode("ascii") + crlf)
    body = b"".join(chunks)
    return body, f"multipart/form-data; boundary={boundary}"


def cosine_similarity(vec_a: list[float], vec_b: list[float]) -> float:
    if len(vec_a) != len(vec_b) or not vec_a:
        raise ValueError(f"Vector length mismatch: {len(vec_a)} vs {len(vec_b)}")
    dot = sum(a * b for a, b in zip(vec_a, vec_b))
    norm_a = math.sqrt(sum(a * a for a in vec_a))
    norm_b = math.sqrt(sum(b * b for b in vec_b))
    if norm_a == 0.0 or norm_b == 0.0:
        return 0.0
    return dot / (norm_a * norm_b)


class ApiClient:
    """Zero-dependency HTTP client built on urllib.request."""

    def __init__(
        self,
        base_url: str,
        api_key: str | None = None,
        session_id: str | None = None,
        extra_headers: dict[str, str] | None = None,
        timeout: float = DEFAULT_TIMEOUT,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.session_id = session_id or str(uuid.uuid4())
        self.extra_headers = dict(extra_headers or {})
        self.timeout = timeout

    def default_headers(self, include_auth: bool = True) -> dict[str, str]:
        headers: dict[str, str] = {
            "User-Agent": DEFAULT_USER_AGENT,
            "Accept": "application/json, */*",
        }
        if include_auth and self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        if "opencode.ai" in self.base_url.lower():
            headers["x-opencode-session"] = self.session_id
        headers.update(self.extra_headers)
        return headers

    def request_raw(
        self,
        method: str,
        endpoint: str,
        *,
        body: bytes | None = None,
        content_type: str | None = None,
        headers: dict[str, str] | None = None,
        include_auth: bool = True,
    ) -> tuple[int, dict[str, str], bytes]:
        url = build_url(self.base_url, endpoint)
        req_headers = self.default_headers(include_auth=include_auth)
        if content_type:
            req_headers["Content-Type"] = content_type
        if headers:
            req_headers.update(headers)

        req = urllib.request.Request(url=url, data=body, headers=req_headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                status = getattr(resp, "status", 200)
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                return status, resp_headers, resp.read()
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace")
            raise ApiError(
                f"HTTP {exc.code} {exc.reason} for {method} {url}\n{err_body}",
                status=exc.code,
                body=err_body,
            ) from exc
        except urllib.error.URLError as exc:
            raise ApiError(f"Network error for {method} {url}: {exc.reason}") from exc

    def request_json(
        self,
        method: str,
        endpoint: str,
        payload: dict[str, Any] | None = None,
    ) -> Any:
        body = json.dumps(payload).encode("utf-8") if payload is not None else None
        content_type = "application/json" if payload is not None else None
        _, _, raw = self.request_raw(method, endpoint, body=body, content_type=content_type)
        text = raw.decode("utf-8", errors="replace").strip()
        if not text:
            return {}
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return {"raw_text": text}

    def stream_sse(
        self,
        endpoint: str,
        payload: dict[str, Any],
    ) -> None:
        url = build_url(self.base_url, endpoint)
        req_headers = self.default_headers()
        req_headers["Content-Type"] = "application/json"
        req_headers["Accept"] = "text/event-stream"
        req = urllib.request.Request(
            url=url,
            data=json.dumps(payload).encode("utf-8"),
            headers=req_headers,
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                for raw_line in resp:
                    line = raw_line.decode("utf-8", errors="replace").strip()
                    if not line or not line.startswith("data:"):
                        continue
                    data_str = line[5:].strip()
                    if data_str == "[DONE]":
                        break
                    try:
                        chunk = json.loads(data_str)
                    except json.JSONDecodeError:
                        continue
                    choices = chunk.get("choices") or []
                    if choices:
                        delta = choices[0].get("delta") or {}
                        content = delta.get("content")
                        if content:
                            sys.stdout.write(content)
                            sys.stdout.flush()
                sys.stdout.write("\n")
                sys.stdout.flush()
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace")
            raise ApiError(
                f"HTTP {exc.code} {exc.reason} for POST {url}\n{err_body}",
                status=exc.code,
                body=err_body,
            ) from exc
        except urllib.error.URLError as exc:
            raise ApiError(f"Network error for POST {url}: {exc.reason}") from exc

    def download_url(self, url: str) -> bytes:
        _, _, data = self.request_raw("GET", url, include_auth=False)
        return data


def _print_json(data: Any) -> None:
    print(json.dumps(data, indent=2, ensure_ascii=False))


def _save_bytes(path: Path, data: bytes) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def _indexed_output_path(base_path: Path, index: int, total: int) -> Path:
    if total <= 1:
        return base_path
    return base_path.with_name(f"{base_path.stem}_{index + 1}{base_path.suffix}")


def _merge_extra_json(payload: dict[str, Any], extra_arg: str | None) -> dict[str, Any]:
    if not extra_arg:
        return payload
    extra = load_json_or_at_file(extra_arg)
    if not isinstance(extra, dict):
        raise SystemExit("--extra-json must be a JSON object.")
    merged = dict(payload)
    merged.update(extra)
    return merged


# ---------------------------------------------------------------------------
# Subcommand handlers
# ---------------------------------------------------------------------------


def cmd_models(client: ApiClient, args: argparse.Namespace) -> int:
    data = client.request_json("GET", args.endpoint)
    if args.raw:
        _print_json(data)
        return 0
    items = data.get("data") if isinstance(data, dict) else data
    if not isinstance(items, list):
        _print_json(data)
        return 0
    needle = (args.filter or "").lower()
    ids: list[str] = []
    for item in items:
        model_id = item.get("id") if isinstance(item, dict) else str(item)
        if not model_id:
            continue
        if needle and needle not in model_id.lower():
            continue
        ids.append(model_id)
    for model_id in sorted(ids):
        print(model_id)
    return 0


def cmd_chat(client: ApiClient, args: argparse.Namespace) -> int:
    messages: list[dict[str, Any]] = []
    if args.messages_json:
        loaded = load_json_or_at_file(args.messages_json)
        if not isinstance(loaded, list):
            raise SystemExit("--messages-json must be a JSON array of message objects.")
        messages.extend(loaded)
    else:
        if args.system:
            messages.append({"role": "system", "content": load_text_or_at_file(args.system)})
        prompt_text = args.prompt
        if prompt_text == "-" or (prompt_text is None and not sys.stdin.isatty()):
            prompt_text = sys.stdin.read()
        elif prompt_text is not None:
            prompt_text = load_text_or_at_file(prompt_text)

        if not prompt_text and not args.image:
            raise SystemExit("Provide --prompt, --messages-json, --image, or pipe text via stdin.")

        if args.image:
            parts: list[dict[str, Any]] = []
            if prompt_text:
                parts.append({"type": "text", "text": prompt_text})
            for img in args.image:
                if img.startswith("http://") or img.startswith("https://"):
                    url = img
                else:
                    b64, mime = file_to_base64(Path(img).expanduser())
                    url = f"data:{mime};base64,{b64}"
                parts.append({"type": "image_url", "image_url": {"url": url}})
            messages.append({"role": "user", "content": parts})
        else:
            messages.append({"role": "user", "content": prompt_text})

    payload: dict[str, Any] = {"model": args.model, "messages": messages}
    if args.temperature is not None:
        payload["temperature"] = args.temperature
    if args.max_tokens is not None:
        payload["max_tokens"] = args.max_tokens
    if args.stream:
        payload["stream"] = True
    payload = _merge_extra_json(payload, args.extra_json)

    if args.stream:
        client.stream_sse(args.endpoint, payload)
        return 0

    data = client.request_json("POST", args.endpoint, payload)
    if args.raw:
        _print_json(data)
        return 0
    choices = data.get("choices") if isinstance(data, dict) else None
    if isinstance(choices, list) and choices:
        msg = choices[0].get("message") or {}
        content = msg.get("content")
        if content is not None:
            print(content)
            return 0
    _print_json(data)
    return 0


def _build_decision_questions(args: argparse.Namespace) -> tuple[dict[str, Any], dict[str, Any]]:
    questions: dict[str, Any] = {}
    base_payload: dict[str, Any] = {}

    if args.questions_json:
        loaded = load_json_or_at_file(args.questions_json)
        if isinstance(loaded, dict):
            if "state" in loaded or "questions" in loaded:
                base_payload.update(loaded)
                if isinstance(loaded.get("questions"), dict):
                    questions.update(loaded["questions"])
            else:
                questions.update(loaded)
        else:
            raise SystemExit("--questions-json must be a JSON object (questions map or full {state, questions} payload).")

    for idx, q in enumerate(args.noul or [], start=1):
        qid, text = (q.split("=", 1) if "=" in q else (f"noul_{idx}", q))
        questions[qid.strip()] = {"type": "noul", "instructions": text.strip()}

    for idx, raw in enumerate(args.choice or [], start=1):
        qid, rest = (raw.split("=", 1) if "=" in raw and ("|" not in raw or raw.index("=") < raw.index("|")) else (f"choice_{idx}", raw))
        if "|" in rest:
            q_text, opts_raw = rest.split("|", 1)
            options = [o.strip() for o in opts_raw.split(",") if o.strip()]
        else:
            q_text = rest
            options = [o.strip() for o in (args.options or "").split(",") if o.strip()]
        criteria: dict[str, str] = {}
        for opt in options:
            if ":" in opt:
                k, v = opt.split(":", 1)
                criteria[k.strip()] = v.strip()
            else:
                criteria[opt] = opt
        entry: dict[str, Any] = {
            "type": "choice",
            "instructions": q_text.strip(),
        }
        if criteria:
            entry["criteria"] = criteria
        questions[qid.strip()] = entry

    for idx, raw in enumerate(args.score or [], start=1):
        qid, text = (raw.split("=", 1) if "=" in raw else (f"score_{idx}", raw))
        entry = {"type": "score", "instructions": text.strip()}
        if args.min_score is not None or args.max_score is not None:
            lo = int(args.min_score if args.min_score is not None else 0)
            hi = int(args.max_score if args.max_score is not None else 5)
            entry["criteria"] = {str(lo): f"minimum ({lo})", str(hi): f"maximum ({hi})"}
        questions[qid.strip()] = entry

    for idx, q in enumerate(args.box or [], start=1):
        qid, text = (q.split("=", 1) if "=" in q else (f"box_{idx}", q))
        questions[qid.strip()] = {"type": "box", "instructions": text.strip()}

    return questions, base_payload


def cmd_decide(client: ApiClient, args: argparse.Namespace) -> int:
    if args.systemone:
        endpoint = "/systemone"
    elif args.endpoint:
        endpoint = args.endpoint
    elif "opencode.ai" in client.base_url.lower() or "typesafe.ai" in client.base_url.lower():
        endpoint = "/systemone"
    else:
        endpoint = "/decisions"

    questions, base_payload = _build_decision_questions(args)
    if not questions and not base_payload:
        raise SystemExit(
            "Provide --questions-json or at least one of --noul, --choice, --score, --box."
        )

    payload: dict[str, Any] = dict(base_payload)
    payload["model"] = args.model
    if questions:
        payload["questions"] = questions
    if args.context:
        payload["state"] = load_text_or_at_file(args.context)
    elif "state" not in payload:
        payload["state"] = ""

    if args.image:
        assets = list(payload.get("assets") or [])
        for idx, img_str in enumerate(args.image, start=len(assets) + 1):
            img_path = Path(img_str).expanduser()
            b64, mime = file_to_base64(img_path)
            assets.append(
                {
                    "id": f"asset_{idx}",
                    "type": "image",
                    "filename": img_path.name,
                    "mime_type": mime,
                    "data": b64,
                }
            )
        payload["assets"] = assets

    payload = _merge_extra_json(payload, args.extra_json)
    data = client.request_json("POST", endpoint, payload)
    _print_json(data)
    return 0


def cmd_embed(client: ApiClient, args: argparse.Namespace) -> int:
    inputs: list[str] = [load_text_or_at_file(x) for x in (args.input or [])]
    if args.compare:
        inputs.append(load_text_or_at_file(args.compare))
    if not inputs and not sys.stdin.isatty():
        piped = sys.stdin.read().strip()
        if piped:
            inputs.append(piped)
    if not inputs:
        raise SystemExit("Provide at least one --input text (or pipe via stdin).")

    payload: dict[str, Any] = {
        "model": args.model,
        "input": inputs if len(inputs) > 1 else inputs[0],
    }
    if args.dimensions is not None:
        payload["dimensions"] = args.dimensions
    payload = _merge_extra_json(payload, args.extra_json)

    data = client.request_json("POST", args.endpoint, payload)
    if args.raw:
        _print_json(data)
        return 0

    rows = data.get("data") if isinstance(data, dict) else None
    if not isinstance(rows, list):
        _print_json(data)
        return 0

    vectors: list[list[float]] = []
    for row in sorted(rows, key=lambda r: r.get("index", 0)):
        emb = row.get("embedding")
        if isinstance(emb, list):
            vectors.append([float(x) for x in emb])

    summary: dict[str, Any] = {
        "model": data.get("model", args.model),
        "count": len(vectors),
        "dimensions": len(vectors[0]) if vectors else 0,
        "embeddings": [
            {
                "index": idx,
                "preview": [round(v, 6) for v in vec[:5]],
                "norm": round(math.sqrt(sum(v * v for v in vec)), 6),
            }
            for idx, vec in enumerate(vectors)
        ],
    }

    if (args.similarity or args.compare) and len(vectors) >= 2:
        pairs: list[dict[str, Any]] = []
        for i in range(len(vectors)):
            for j in range(i + 1, len(vectors)):
                pairs.append(
                    {
                        "pair": [i, j],
                        "cosine_similarity": round(cosine_similarity(vectors[i], vectors[j]), 6),
                    }
                )
        summary["similarities"] = pairs

    _print_json(summary)
    return 0


def cmd_image(client: ApiClient, args: argparse.Namespace) -> int:
    payload: dict[str, Any] = {
        "model": args.model,
        "prompt": load_text_or_at_file(args.prompt),
        "n": args.n,
        "size": args.size,
    }
    if args.quality:
        payload["quality"] = args.quality
    if args.response_format:
        payload["response_format"] = args.response_format
    payload = _merge_extra_json(payload, args.extra_json)

    out_path = Path(args.output or f"image_{int(time.time())}.png").expanduser()
    _, resp_headers, raw = client.request_raw(
        "POST",
        args.endpoint,
        body=json.dumps(payload).encode("utf-8"),
        content_type="application/json",
    )

    ctype = resp_headers.get("content-type", "")
    if ctype.startswith("image/"):
        saved = _save_bytes(out_path, raw)
        print(f"Saved: {saved}")
        return 0

    data = json.loads(raw.decode("utf-8", errors="replace"))
    if args.raw:
        _print_json(data)
        return 0

    items = data.get("data") if isinstance(data, dict) else None
    if not isinstance(items, list) or not items:
        _print_json(data)
        return 0

    saved_paths: list[str] = []
    for idx, item in enumerate(items):
        target = _indexed_output_path(out_path, idx, len(items))
        if isinstance(item, dict) and item.get("b64_json"):
            img_bytes = base64.b64decode(item["b64_json"])
            _save_bytes(target, img_bytes)
            saved_paths.append(str(target))
        elif isinstance(item, dict) and item.get("url"):
            img_bytes = client.download_url(item["url"])
            _save_bytes(target, img_bytes)
            saved_paths.append(str(target))

    if saved_paths:
        for p in saved_paths:
            print(f"Saved: {p}")
    else:
        _print_json(data)
    return 0


def cmd_transcribe(client: ApiClient, args: argparse.Namespace) -> int:
    audio_path = Path(args.file).expanduser()
    if not audio_path.is_file():
        raise SystemExit(f"Audio file not found: {audio_path}")

    fields: list[tuple[str, str]] = [("model", args.model)]
    if args.language:
        fields.append(("language", args.language))
    if args.prompt:
        fields.append(("prompt", load_text_or_at_file(args.prompt)))
    if args.response_format:
        fields.append(("response_format", args.response_format))
    if args.temperature is not None:
        fields.append(("temperature", str(args.temperature)))

    mime = guess_mime_type(audio_path, default="audio/mpeg")
    files = [("file", audio_path.name, audio_path.read_bytes(), mime)]
    body, content_type = encode_multipart_formdata(fields, files)

    _, _, raw = client.request_raw("POST", args.endpoint, body=body, content_type=content_type)
    text = raw.decode("utf-8", errors="replace")

    if args.raw:
        print(text)
        return 0

    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        print(text)
        return 0

    if isinstance(parsed, dict) and "text" in parsed and args.response_format in (None, "json"):
        print(parsed["text"])
    else:
        _print_json(parsed)
    return 0


def _extract_media_from_json(
    client: ApiClient, data: Any, out_path: Path
) -> tuple[bool, Path | None]:
    """Attempt to extract base64 or URL media bytes from common provider JSON shapes."""
    if not isinstance(data, dict):
        return False, None

    candidates: list[dict[str, Any]] = [data]
    for list_key in ("data", "predictions", "output", "outputs", "audio", "videos"):
        val = data.get(list_key)
        if isinstance(val, list) and val and isinstance(val[0], dict):
            candidates.append(val[0])
        elif isinstance(val, dict):
            candidates.append(val)

    for obj in candidates:
        for b64_key in ("b64_json", "audio_base64", "bytesBase64Encoded", "audio", "video"):
            val = obj.get(b64_key)
            if isinstance(val, str) and len(val) > 64 and not val.startswith("http"):
                raw_b64 = val.split(",", 1)[1] if val.startswith("data:") and "," in val else val
                try:
                    _save_bytes(out_path, base64.b64decode(raw_b64))
                    return True, out_path
                except Exception:
                    pass
        for url_key in ("url", "audio_url", "video_url", "download_url"):
            val = obj.get(url_key)
            if isinstance(val, str) and (val.startswith("http://") or val.startswith("https://")):
                _save_bytes(out_path, client.download_url(val))
                return True, out_path

    return False, None


def _poll_job(
    client: ApiClient,
    status_endpoint: str,
    interval: float,
    timeout: float,
) -> Any:
    deadline = time.monotonic() + timeout
    terminal_ok = {"completed", "succeeded", "success", "done", "ready", "finished"}
    terminal_err = {"failed", "error", "cancelled", "canceled", "rejected"}

    while True:
        data = client.request_json("GET", status_endpoint)
        status = str(data.get("status", "")).lower() if isinstance(data, dict) else ""
        if status in terminal_ok or status in terminal_err:
            return data
        if time.monotonic() >= deadline:
            return data
        time.sleep(interval)


def cmd_tts(client: ApiClient, args: argparse.Namespace) -> int:
    payload: dict[str, Any] = {
        "model": args.model,
        "input": load_text_or_at_file(args.input),
        "voice": args.voice,
        "response_format": args.format,
    }
    if args.speed is not None:
        payload["speed"] = args.speed
    if args.instructions:
        payload["instructions"] = load_text_or_at_file(args.instructions)
    payload = _merge_extra_json(payload, args.extra_json)

    out_path = Path(args.output or f"speech_{int(time.time())}.{args.format}").expanduser()
    _, resp_headers, raw = client.request_raw(
        "POST",
        args.endpoint,
        body=json.dumps(payload).encode("utf-8"),
        content_type="application/json",
    )
    ctype = resp_headers.get("content-type", "")
    if "application/json" not in ctype:
        _save_bytes(out_path, raw)
        print(f"Saved: {out_path}")
        return 0

    data = json.loads(raw.decode("utf-8", errors="replace"))
    ok, saved = _extract_media_from_json(client, data, out_path)
    if ok and saved:
        print(f"Saved: {saved}")
        return 0
    _print_json(data)
    return 0


def cmd_music(client: ApiClient, args: argparse.Namespace) -> int:
    endpoint = args.endpoint or os.environ.get("MUSIC_API_ENDPOINT") or "/audio/music"
    payload: dict[str, Any] = {
        "model": args.model,
        "prompt": load_text_or_at_file(args.prompt),
    }
    if args.negative_prompt:
        payload["negative_prompt"] = args.negative_prompt
    if args.duration is not None:
        payload["duration"] = args.duration
    if args.seed is not None:
        payload["seed"] = args.seed
    if args.format:
        payload["response_format"] = args.format
    payload = _merge_extra_json(payload, args.extra_json)

    ext = args.format or "wav"
    out_path = Path(args.output or f"music_{int(time.time())}.{ext}").expanduser()
    _, resp_headers, raw = client.request_raw(
        "POST",
        endpoint,
        body=json.dumps(payload).encode("utf-8"),
        content_type="application/json",
    )
    ctype = resp_headers.get("content-type", "")
    if "application/json" not in ctype:
        _save_bytes(out_path, raw)
        print(f"Saved: {out_path}")
        return 0

    data = json.loads(raw.decode("utf-8", errors="replace"))
    if args.poll and isinstance(data, dict) and data.get("id"):
        status = str(data.get("status", "")).lower()
        if status not in ("completed", "succeeded", "done", "ready", "failed", "error"):
            data = _poll_job(
                client,
                f"{endpoint.rstrip('/')}/{data['id']}",
                args.poll_interval,
                args.poll_timeout,
            )

    if not args.raw:
        ok, saved = _extract_media_from_json(client, data, out_path)
        if ok and saved:
            print(f"Saved: {saved}")
            return 0
    _print_json(data)
    return 0


def cmd_video(client: ApiClient, args: argparse.Namespace) -> int:
    endpoint = args.endpoint.rstrip("/")
    if args.status_id:
        status_ep = f"{endpoint}/{args.status_id}"
        if args.poll:
            data = _poll_job(client, status_ep, args.poll_interval, args.poll_timeout)
        else:
            data = client.request_json("GET", status_ep)
    else:
        if not args.prompt:
            raise SystemExit("Provide --prompt (or --status-id to check an existing video job).")
        payload: dict[str, Any] = {
            "model": args.model,
            "prompt": load_text_or_at_file(args.prompt),
        }
        if args.duration is not None:
            payload["duration"] = args.duration
        if args.aspect_ratio:
            payload["aspect_ratio"] = args.aspect_ratio
        if args.resolution:
            payload["resolution"] = args.resolution
        if args.image:
            img_path = Path(args.image).expanduser()
            b64, mime = file_to_base64(img_path)
            payload["image"] = f"data:{mime};base64,{b64}"
        payload = _merge_extra_json(payload, args.extra_json)

        data = client.request_json("POST", endpoint, payload)
        if args.poll and isinstance(data, dict) and data.get("id"):
            status = str(data.get("status", "")).lower()
            if status not in ("completed", "succeeded", "done", "ready", "failed", "error"):
                data = _poll_job(
                    client,
                    f"{endpoint}/{data['id']}",
                    args.poll_interval,
                    args.poll_timeout,
                )

    if args.output and not args.raw:
        out_path = Path(args.output).expanduser()
        ok, saved = _extract_media_from_json(client, data, out_path)
        if ok and saved:
            print(f"Saved: {saved}")
            return 0

    _print_json(data)
    return 0


# ---------------------------------------------------------------------------
# Argument parser
# ---------------------------------------------------------------------------


def _add_global_flags(parser: argparse.ArgumentParser, suppress_defaults: bool = False) -> None:
    d_none = argparse.SUPPRESS if suppress_defaults else None
    d_timeout = argparse.SUPPRESS if suppress_defaults else DEFAULT_TIMEOUT
    d_false = argparse.SUPPRESS if suppress_defaults else False

    parser.add_argument(
        "--base-url",
        default=d_none,
        help=f"API base URL (default: $API_BASE_URL or {DEFAULT_BASE_URL})",
    )
    parser.add_argument(
        "--api-key",
        default=d_none,
        help="API key (fallback: $OPENCODE_API_KEY, $OPENAI_API_KEY, ~/.local/share/opencode/auth.json)",
    )
    parser.add_argument(
        "--session-id",
        default=d_none,
        help="Session UUID (auto-generated; sent as x-opencode-session for opencode.ai)",
    )
    parser.add_argument(
        "--header",
        action="append",
        dest="_sub_header" if suppress_defaults else "header",
        default=argparse.SUPPRESS if suppress_defaults else [],
        metavar="Key=Value",
        help="Repeatable custom HTTP header (Key=Value)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=d_timeout,
        help=f"HTTP timeout in seconds (default: {int(DEFAULT_TIMEOUT)})",
    )
    parser.add_argument(
        "--raw",
        action="store_true",
        default=d_false,
        help="Print raw JSON response without formatting/extraction",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="universal_api.py",
        description="Universal zero-dependency Python 3 API toolkit for all AI model modalities.",
    )
    _add_global_flags(parser, suppress_defaults=False)

    common = argparse.ArgumentParser(add_help=False)
    _add_global_flags(common, suppress_defaults=True)

    sub = parser.add_subparsers(dest="command", required=True)

    # models
    p_models = sub.add_parser("models", parents=[common], help="List available models")
    p_models.add_argument("--filter", help="Case-insensitive substring filter for model IDs")
    p_models.add_argument("--endpoint", default="/models", help="Models endpoint (default: /models)")
    p_models.set_defaults(func=cmd_models)

    # chat
    p_chat = sub.add_parser("chat", parents=[common], help="Chat / coding LLM (/chat/completions)")
    p_chat.add_argument("--model", required=True, help="Model ID")
    p_chat.add_argument("-p", "--prompt", help="User prompt text, @file.txt, or '-' for stdin")
    p_chat.add_argument("--system", help="System prompt text or @file.txt")
    p_chat.add_argument("--messages-json", help="Full messages JSON array or @file.json")
    p_chat.add_argument("--image", action="append", help="Attach image file path or URL (repeatable)")
    p_chat.add_argument("--temperature", type=float, help="Sampling temperature")
    p_chat.add_argument("--max-tokens", type=int, help="Max output tokens")
    p_chat.add_argument("--stream", action="store_true", help="Stream SSE tokens to stdout")
    p_chat.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_chat.add_argument("--endpoint", default="/chat/completions", help="Chat endpoint")
    p_chat.set_defaults(func=cmd_chat)

    # decide
    p_decide = sub.add_parser(
        "decide",
        parents=[common],
        help="Decision / System One models (/decisions or /systemone)",
    )
    p_decide.add_argument("--model", default="jev-1.14", help="Decision model ID (default: jev-1.14)")
    p_decide.add_argument("--questions-json", help="Questions JSON array/object or @file.json")
    p_decide.add_argument("--noul", action="append", help="Quick binary/noul question (repeatable)")
    p_decide.add_argument(
        "--choice",
        action="append",
        help="Quick choice question: 'Question? | opt1,opt2,opt3' (repeatable)",
    )
    p_decide.add_argument("--options", help="Comma-separated options for --choice without '|'")
    p_decide.add_argument("--score", action="append", help="Quick score question (repeatable)")
    p_decide.add_argument("--min-score", type=float, help="Minimum score for --score")
    p_decide.add_argument("--max-score", type=float, help="Maximum score for --score")
    p_decide.add_argument("--box", action="append", help="Quick bounding-box question (repeatable)")
    p_decide.add_argument("--context", help="Optional text context or @file.txt")
    p_decide.add_argument(
        "--image",
        action="append",
        help="Image file path to base64-encode into assets (repeatable)",
    )
    p_decide.add_argument("--systemone", action="store_true", help="Use /systemone endpoint")
    p_decide.add_argument("--endpoint", default=None, help="Decision endpoint (auto: /systemone for OpenCode/TypeSafe, /decisions otherwise)")
    p_decide.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_decide.set_defaults(func=cmd_decide)

    # embed
    p_embed = sub.add_parser(
        "embed", parents=[common], help="Embeddings (/embeddings) + cosine similarity"
    )
    p_embed.add_argument(
        "--model", default="gemini-embedding-2", help="Embedding model (default: gemini-embedding-2)"
    )
    p_embed.add_argument(
        "-i", "--input", action="append", help="Input text or @file.txt (repeatable)"
    )
    p_embed.add_argument("--compare", help="Second text to compare via cosine similarity")
    p_embed.add_argument(
        "--similarity",
        action="store_true",
        help="Compute pairwise cosine similarity for 2+ inputs",
    )
    p_embed.add_argument("--dimensions", type=int, help="Optional output vector dimensions")
    p_embed.add_argument("--endpoint", default="/embeddings", help="Embeddings endpoint")
    p_embed.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_embed.set_defaults(func=cmd_embed)

    # image
    p_img = sub.add_parser(
        "image", parents=[common], help="Image generation (/images/generations, auto-saves PNG)"
    )
    p_img.add_argument(
        "--model",
        default="gpt-image-2.5-sunburst",
        help="Image model (default: gpt-image-2.5-sunburst)",
    )
    p_img.add_argument("-p", "--prompt", required=True, help="Image prompt or @file.txt")
    p_img.add_argument("--size", default="1024x1024", help="Image size (default: 1024x1024)")
    p_img.add_argument("-n", type=int, default=1, help="Number of images (default: 1)")
    p_img.add_argument("--quality", help="Quality level (e.g. high, medium, standard)")
    p_img.add_argument("--response-format", help="Response format (e.g. b64_json, url)")
    p_img.add_argument("-o", "--output", help="Output PNG path (default: image_<timestamp>.png)")
    p_img.add_argument("--endpoint", default="/images/generations", help="Image endpoint")
    p_img.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_img.set_defaults(func=cmd_image)

    # transcribe
    p_tr = sub.add_parser(
        "transcribe",
        parents=[common],
        help="Audio/media transcription (/audio/transcriptions via multipart/form-data)",
    )
    p_tr.add_argument("--model", default="gpt-transcribe", help="Transcription model")
    p_tr.add_argument("-f", "--file", required=True, help="Path to audio/media file")
    p_tr.add_argument("--language", help="ISO-639-1 language code (e.g. ru, en)")
    p_tr.add_argument("--prompt", help="Optional context/glossary prompt or @file.txt")
    p_tr.add_argument("--response-format", help="json, text, srt, verbose_json, vtt")
    p_tr.add_argument("--temperature", type=float, help="Sampling temperature")
    p_tr.add_argument("--endpoint", default="/audio/transcriptions", help="Transcription endpoint")
    p_tr.set_defaults(func=cmd_transcribe)

    # tts
    p_tts = sub.add_parser("tts", parents=[common], help="Text-to-speech (/audio/speech)")
    p_tts.add_argument("--model", default="gpt-4o-mini-tts", help="TTS model")
    p_tts.add_argument("-i", "--input", required=True, help="Text to synthesize or @file.txt")
    p_tts.add_argument("--voice", default="alloy", help="Voice name (default: alloy)")
    p_tts.add_argument("--format", default="mp3", help="Audio format: mp3, wav, opus, flac, aac")
    p_tts.add_argument("--speed", type=float, help="Speech speed multiplier")
    p_tts.add_argument("--instructions", help="Voice style instructions or @file.txt")
    p_tts.add_argument("-o", "--output", help="Output audio path (default: speech_<timestamp>.<fmt>)")
    p_tts.add_argument("--endpoint", default="/audio/speech", help="TTS endpoint")
    p_tts.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_tts.set_defaults(func=cmd_tts)

    # music
    p_mus = sub.add_parser(
        "music", parents=[common], help="Music generation (configurable Lyria/audio endpoint)"
    )
    p_mus.add_argument("--model", default="lyria", help="Music model (default: lyria)")
    p_mus.add_argument("-p", "--prompt", required=True, help="Music prompt or @file.txt")
    p_mus.add_argument("--negative-prompt", help="Negative prompt")
    p_mus.add_argument("--duration", type=float, help="Duration in seconds")
    p_mus.add_argument("--seed", type=int, help="Random seed")
    p_mus.add_argument("--format", default="wav", help="Audio format (default: wav)")
    p_mus.add_argument("-o", "--output", help="Output audio path (default: music_<timestamp>.<fmt>)")
    p_mus.add_argument(
        "--endpoint",
        help="Music endpoint (default: $MUSIC_API_ENDPOINT or /audio/music)",
    )
    p_mus.add_argument("--poll", action="store_true", help="Poll async job if an ID is returned")
    p_mus.add_argument("--poll-interval", type=float, default=5.0, help="Poll interval seconds")
    p_mus.add_argument("--poll-timeout", type=float, default=300.0, help="Poll timeout seconds")
    p_mus.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_mus.set_defaults(func=cmd_music)

    # video
    p_vid = sub.add_parser(
        "video", parents=[common], help="Video generation (/videos with optional async polling)"
    )
    p_vid.add_argument(
        "--model",
        default="grok-imagine-video-1.5",
        help="Video model (default: grok-imagine-video-1.5)",
    )
    p_vid.add_argument("-p", "--prompt", help="Video prompt or @file.txt")
    p_vid.add_argument("--image", help="Optional reference/start-frame image path")
    p_vid.add_argument("--duration", type=int, help="Duration in seconds")
    p_vid.add_argument("--aspect-ratio", help="Aspect ratio (e.g. 16:9, 9:16, 1:1)")
    p_vid.add_argument("--resolution", help="Resolution (e.g. 720p, 1080p)")
    p_vid.add_argument("--status-id", help="Check/poll an existing video job ID instead of creating")
    p_vid.add_argument("--poll", action="store_true", help="Poll job until terminal status")
    p_vid.add_argument("--poll-interval", type=float, default=5.0, help="Poll interval seconds")
    p_vid.add_argument("--poll-timeout", type=float, default=600.0, help="Poll timeout seconds")
    p_vid.add_argument("-o", "--output", help="Optional output MP4 path to download completed video")
    p_vid.add_argument("--endpoint", default="/videos", help="Video endpoint (default: /videos)")
    p_vid.add_argument("--extra-json", help="Extra JSON object or @file.json merged into body")
    p_vid.set_defaults(func=cmd_video)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    base_url = resolve_base_url(args.base_url)
    api_key = resolve_api_key(args.api_key)
    all_headers = list(args.header or []) + list(getattr(args, "_sub_header", None) or [])
    extra_headers = parse_extra_headers(all_headers)

    client = ApiClient(
        base_url=base_url,
        api_key=api_key,
        session_id=args.session_id,
        extra_headers=extra_headers,
        timeout=args.timeout,
    )

    try:
        return int(args.func(client, args))
    except ApiError as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("\nInterrupted.", file=sys.stderr)
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
