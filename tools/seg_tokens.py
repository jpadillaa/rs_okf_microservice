# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "tiktoken==0.9.0",
# ]
# ///
"""Referencia del recuento de tokens del segmentador (plan 5, SEG2).

Cuenta con `cl100k_base` de `tiktoken 0.9.0` y codificación ordinaria cada texto de
`crates/okf-segmenter/tests/data/tokens.json` y reescribe su campo `tokens`. La prueba
`tokens_match_tiktoken` del segmentador compara su recuento con estas cifras.

Uso: uv run tools/seg_tokens.py
"""

import json
import pathlib

import tiktoken

PATH = pathlib.Path(__file__).resolve().parent.parent / "crates/okf-segmenter/tests/data/tokens.json"


def main() -> None:
    enc = tiktoken.get_encoding("cl100k_base")
    cases = json.loads(PATH.read_text(encoding="utf-8"))
    for case in cases:
        case["tokens"] = len(enc.encode_ordinary(case["text"]))
    PATH.write_text(json.dumps(cases, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"{len(cases)} casos en {PATH}")


if __name__ == "__main__":
    main()
