"""Compare RTK byte estimates with o200k_base on agent-visible output pairs.

Install tiktoken and warm its vocabulary cache before an offline run:
    python -c 'import tiktoken; tiktoken.get_encoding("o200k_base")'
    python scripts/token_savings.py < pairs.jsonl

Each line represents one invocation, including any follow-up recall outputs:
    {"raw": "original preview", "kept": "summary", "recalls": ["extra output"]}

Use the text the host would show after its own limits on each side. Only counts
are printed. These are output tokens under one encoding, not provider billing.
"""
import json
import sys

import tiktoken


def savings(raw, kept, recalls, count):
    before = count(raw)
    after = count(kept)
    replay = sum(map(count, recalls))
    return {"raw": before, "kept": after, "recall": replay, "net": before - after - replay}


def estimate(text):
    return (len(text.encode("utf-8")) + 3) // 4


def parse(line):
    row = json.loads(line)
    if not isinstance(row, dict):
        raise ValueError
    raw, kept = row.get("raw"), row.get("kept")
    recalls = row.get("recalls", [])
    if not isinstance(recalls, list) or not all(isinstance(x, str) for x in [raw, kept, *recalls]):
        raise ValueError
    return raw, kept, recalls


def main():
    encoding = tiktoken.get_encoding("o200k_base")
    for number, line in enumerate(sys.stdin, 1):
        try:
            pair = parse(line)
        except ValueError:
            sys.exit(f"Invalid output pair on line {number}")
        print(json.dumps({
            "bytes_div_4": savings(*pair, estimate),
            "o200k_base": savings(*pair, lambda text: len(encoding.encode_ordinary(text))),
        }))


if __name__ == "__main__":
    main()
