"""Dynamic Chinese/English wake-word -> Sherpa-ONNX keywords.txt compiler & router."""

from __future__ import annotations

import logging
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Mapping

logger = logging.getLogger("xa_voice.keywords")

_PUNCT_RE = re.compile(r"[\s,，.。!！?？、;；:：\"'“”‘’()（）\[\]【】~～\-—_]+")

try:
    from pypinyin import Style, pinyin  # type: ignore
except ImportError:  # pragma: no cover - optional fallback for minimal test envs
    pinyin = None
    Style = None


@dataclass(frozen=True)
class WakeWordRoute:
    wake_word: str
    target_skill: str | None  # None => global wake word (route across all skills)


def load_token_set(tokens_path: Path | None) -> set[str]:
    if not tokens_path or not tokens_path.is_file():
        return set()
    tokens: set[str] = set()
    for line in tokens_path.read_text(encoding="utf-8").splitlines():
        parts = line.strip().split()
        if parts:
            tokens.add(parts[0])
    return tokens


def word_to_sherpa_tokens(word: str, valid_tokens: set[str] | None = None) -> list[str]:
    """Converts a Chinese wake word (e.g. '贾维斯') into Sherpa-ONNX wenetspeech
    initial + toned-final phone tokens (e.g. ['j', 'iǎ', 'w', 'éi', 's', 'ī'])."""
    cleaned = word.strip()
    if not cleaned:
        return []

    if pinyin is None or Style is None:
        # Fallback: character-level tokens if pypinyin is not installed
        return [ch for ch in cleaned if not ch.isspace()]

    initials = pinyin(cleaned, style=Style.INITIALS, strict=False, errors="default")
    finals = pinyin(cleaned, style=Style.FINALS_TONE, strict=False, errors="default")

    tokens: list[str] = []
    for ini_list, fin_list in zip(initials, finals):
        ini = ini_list[0].strip() if ini_list else ""
        fin = fin_list[0].strip() if fin_list else ""
        if ini:
            if not valid_tokens or ini in valid_tokens:
                tokens.append(ini)
        if fin:
            if not valid_tokens or fin in valid_tokens:
                tokens.append(fin)
            elif ini and valid_tokens and (ini + fin) in valid_tokens:
                if tokens and tokens[-1] == ini:
                    tokens.pop()
                tokens.append(ini + fin)
    return tokens


def build_keywords_table(
    global_words: Iterable[str],
    skill_routes: Iterable[tuple[str, Iterable[str]]],
    valid_tokens: set[str] | None = None,
) -> tuple[str, dict[str, str | None]]:
    """Builds `(keywords_txt_content, wake_word -> target_skill)` map.

    Skill-specific wake words take precedence over global wake words if duplicated.
    """
    route_map: dict[str, str | None] = {}
    ordered_words: list[str] = []

    for skill_id, words in skill_routes:
        sid = skill_id.strip()
        if not sid:
            continue
        for w in words:
            clean = w.strip()
            if clean and clean not in route_map:
                route_map[clean] = sid
                ordered_words.append(clean)

    for w in global_words:
        clean = w.strip()
        if clean and clean not in route_map:
            route_map[clean] = None
            ordered_words.append(clean)

    lines: list[str] = []
    for w in ordered_words:
        toks = word_to_sherpa_tokens(w, valid_tokens)
        if not toks:
            logger.warning("skipping wake word with empty tokens: %s", w)
            continue
        # Format: "<tok1> <tok2> ... @<display_name>"
        primary = " ".join(toks)
        lines.append(f"{primary} @{w}")
        # Also emit a neutral-tone variant when toneless finals exist in tokens.txt
        # (natural spoken Mandarin often softens repeated or trailing syllables)
        if pinyin is not None and Style is not None and valid_tokens:
            relaxed = _word_to_relaxed_tokens(w, valid_tokens)
            relaxed_str = " ".join(relaxed)
            if relaxed and relaxed_str != primary:
                lines.append(f"{relaxed_str} @{w}")

    return ("\n".join(lines) + ("\n" if lines else "")), route_map


def _word_to_relaxed_tokens(word: str, valid_tokens: set[str]) -> list[str]:
    """Replaces finals with their toneless counterpart whenever present in tokens.txt."""
    cleaned = word.strip()
    if not cleaned or pinyin is None or Style is None:
        return []
    initials = pinyin(cleaned, style=Style.INITIALS, strict=False, errors="default")
    finals_tone = pinyin(cleaned, style=Style.FINALS_TONE, strict=False, errors="default")
    finals_plain = pinyin(cleaned, style=Style.FINALS, strict=False, errors="default")
    tokens: list[str] = []
    for ini_l, fin_t_l, fin_p_l in zip(initials, finals_tone, finals_plain):
        ini = ini_l[0].strip() if ini_l else ""
        fin_t = fin_t_l[0].strip() if fin_t_l else ""
        fin_p = fin_p_l[0].strip() if fin_p_l else ""
        if ini and ini in valid_tokens:
            tokens.append(ini)
        if fin_p and fin_p in valid_tokens:
            tokens.append(fin_p)
        elif fin_t and fin_t in valid_tokens:
            tokens.append(fin_t)
    return tokens


def strip_punctuation(text: str) -> str:
    return _PUNCT_RE.sub("", text).strip()


def _char_toneless_pinyin(ch: str) -> str:
    if pinyin is None or Style is None:
        return ch.lower()
    res = pinyin(ch, style=Style.NORMAL, strict=False, errors="default")
    return res[0][0].lower() if res and res[0] else ch.lower()


def match_wake_word_in_text(
    text: str,
    route_map: Mapping[str, str | None],
) -> tuple[str, str | None, str] | None:
    """Matches any configured wake word inside an ASR transcript (exact or toneless-pinyin fuzzy).

    Returns `(wake_word, target_skill, remaining_command_text)` or `None`.
    """
    cleaned = strip_punctuation(text)
    if not cleaned or not route_map:
        return None

    # Sort longer wake words first so more specific phrases match first
    candidates = sorted(route_map.keys(), key=len, reverse=True)

    # 1. Exact substring match (case-insensitive)
    lower_cleaned = cleaned.lower()
    for wake in candidates:
        w_clean = strip_punctuation(wake).lower()
        if not w_clean:
            continue
        idx = lower_cleaned.find(w_clean)
        if idx != -1:
            remainder = cleaned[idx + len(w_clean) :].strip()
            return wake, route_map[wake], remainder

    # 2. Toneless pinyin sequence match for >=3-char wake words (catches homophones like 都包豆包)
    if pinyin is not None and Style is not None:
        text_chars = list(cleaned)
        text_py = [_char_toneless_pinyin(c) for c in text_chars]
        for wake in candidates:
            w_clean = strip_punctuation(wake)
            if len(w_clean) < 3:
                continue
            w_py = [_char_toneless_pinyin(c) for c in w_clean]
            w_len = len(w_py)
            if w_len == 0 or w_len > len(text_py):
                continue
            for i in range(len(text_py) - w_len + 1):
                if text_py[i : i + w_len] == w_py:
                    remainder = "".join(text_chars[i + w_len :]).strip()
                    return wake, route_map[wake], remainder

        # 3. Fuzzy toneless-pinyin match for >=4-char wake words (handles fast/slurred speech
        #    e.g. '豆吧豆吧' / '斗吧逗吧' -> '豆包豆包')
        for wake in candidates:
            w_clean = strip_punctuation(wake)
            if len(w_clean) < 4:
                continue
            w_py = [_char_toneless_pinyin(c) for c in w_clean]
            w_len = len(w_py)
            if w_len > len(text_py):
                continue
            target_joined = "".join(w_py)
            max_dist = 2 if len(target_joined) >= 10 else 1
            for i in range(len(text_py) - w_len + 1):
                window_joined = "".join(text_py[i : i + w_len])
                if _levenshtein(window_joined, target_joined) <= max_dist:
                    remainder = "".join(text_chars[i + w_len :]).strip()
                    return wake, route_map[wake], remainder

    return None


def _levenshtein(a: str, b: str) -> int:
    if a == b:
        return 0
    if len(a) < len(b):
        a, b = b, a
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, start=1):
        curr = [i] + [0] * len(b)
        for j, cb in enumerate(b, start=1):
            cost = 0 if ca == cb else 1
            curr[j] = min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
        prev = curr
    return prev[-1]
