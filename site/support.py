#!/usr/bin/env python3
"""Writes the ways to pay into the sponsor pages from support.json.

support.json is the one list of payment methods. A method is shown only when
at least one of its values (url, upi_id, qr) is filled in, so an empty entry
stays hidden until it is real. Each page lists the methods for its own
regions first (UPI on the English page, Alipay and WeChat Pay on the Chinese
one), then the rest, each group in the order of the file.

Only the text between `<!--support:methods-->` and `<!--/support-->` changes.

    python3 site/support.py            rewrite the pages
    python3 site/support.py --check    exit 1 if a page is out of date (CI)

--config reads another support.json; its qr paths are relative to the folder
it is in. --out writes the pages to another folder, for trying values without
touching the real files. Any problem (a missing QR image, a link that is not
https) stops the run before a file is written.
"""

import argparse
import html
import json
import os
import re
import sys
import urllib.parse

SITE = os.path.dirname(os.path.abspath(__file__))
PAGES = {"en": "sponsor.html", "zh": "zh-sponsor.html"}
# The home pages, where msstore_url adds a line under the download buttons.
HOMES = {"en": "index.html", "zh": "zh.html"}
VALUES = ("url", "upi_id", "qr")


def marker(name):
    return re.compile(rf"(<!--support:{name}-->)(.*?)(<!--/support-->)", re.S)


MARKER = marker("methods")
STORE = marker("store")

TEXT = {
    "en": {
        "upi_id": "UPI ID",
        "upi_app": "Pay with a UPI app",
        "show": "Show the {name} code",
        "alt": "{name} QR code",
        "store": "Get the signed version on the Microsoft Store",
        "free": ". The download above stays free.",
    },
    "zh": {
        "upi_id": "UPI ID",
        "upi_app": "用 UPI 应用支付",
        "show": "显示{name}收款码",
        "alt": "{name}收款二维码",
        "store": "在 Microsoft Store 获取已签名的版本",
        "free": "。上面的下载仍然免费。",
    },
}

QR_SIZE = 200


def fail(msg):
    raise SystemExit(f"support: {msg}; nothing was changed")


def value(method, key):
    v = method.get(key, "")
    if not isinstance(v, str):
        fail(f"{method.get('id')!r}: {key} is not a string")
    return v.strip()


def shown(method):
    return any(value(method, k) for k in VALUES)


def ordered(methods, first):
    visible = [m for m in methods if shown(m)]
    top = [m for m in visible if set(m.get("regions", [])) & set(first)]
    return top + [m for m in visible if m not in top]


def phrase(template, name, lang):
    text = template.format(name=name)
    if lang == "zh":
        # A space between Chinese and Latin text, as the zh pages write it.
        text = re.sub(r"([\u4e00-\u9fff])([A-Za-z0-9])", r"\1 \2", text)
        text = re.sub(r"([A-Za-z0-9])([\u4e00-\u9fff])", r"\1 \2", text)
    return text


def render(method, lang, qr_root):
    t = TEXT[lang]
    mid = method["id"]
    name = method["name"][lang]
    note = method["note"][lang]
    track = f'data-umami-event="support-{html.escape(mid)}" data-umami-event-page="{lang}"'
    e = html.escape

    url, upi, qr = (value(method, k) for k in VALUES)
    out = [f'<li class="pay" id="pay-{e(mid)}">']
    if url:
        if not url.startswith("https://"):
            fail(f"{mid!r}: url must start with https://")
        out.append(f'<a class="pay-name" href="{e(url)}" {track}>{e(name)}</a>')
    else:
        out.append(f'<span class="pay-name">{e(name)}</span>')
    out.append(f"<span>{e(note)}</span>")
    if upi:
        link = "upi://pay?" + urllib.parse.urlencode(
            {"pa": upi, "pn": "HatchZip", "cu": "INR"}, safe="@"
        )
        out.append(f'<span>{e(t["upi_id"])}: <code>{e(upi)}</code></span>')
        out.append(f'<a href="{e(link)}" {track}>{e(t["upi_app"])}</a>')
    if qr:
        path = os.path.normpath(os.path.join(qr_root, qr))
        if os.path.isabs(qr) or not path.startswith(qr_root + os.sep):
            fail(f"{mid!r}: qr {qr!r} must be a path under site/")
        if not os.path.isfile(path):
            fail(f"{mid!r}: qr image {path} does not exist")
        alt = phrase(t["alt"], name, lang)
        img = (
            f'<img class="pay-qr" src="{e(qr)}" width="{QR_SIZE}" height="{QR_SIZE}" '
            f'alt="{e(alt)}">'
        )
        if url or upi:
            out.append(img)
        else:
            show = phrase(t["show"], name, lang)
            out.append(f"<details><summary {track}>{e(show)}</summary>{img}</details>")
    out.append("</li>")
    return "\n".join(out)


def block(config, lang, qr_root):
    first = config["pages"][lang]["first"]
    items = [render(m, lang, qr_root) for m in ordered(config["methods"], first)]
    if not items:
        return "\n"
    return '\n<ul class="pays">\n' + "\n".join(items) + "\n</ul>\n"


def store_block(config, lang):
    url = config.get("msstore_url", "")
    if not isinstance(url, str):
        fail("msstore_url is not a string")
    url = url.strip()
    if not url:
        return "\n"
    if not url.startswith("https://"):
        fail("msstore_url must start with https://")
    t, e = TEXT[lang], html.escape
    track = f'data-umami-event="support-msstore" data-umami-event-page="{lang}"'
    return (
        f'\n<p class="note store"><a href="{e(url)}" {track}>{e(t["store"])}</a>'
        f'{e(t["free"])}</p>\n'
    )


def fill(name, pattern, body, label):
    with open(os.path.join(SITE, name), encoding="utf-8") as f:
        text = f.read()
    if len(pattern.findall(text)) != 1:
        fail(f"{name} needs exactly one <!--support:{label}--> ... <!--/support--> block")
    return text, pattern.sub(lambda m: m.group(1) + body + m.group(3), text)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--check", action="store_true", help="exit 1 if a page would change")
    ap.add_argument("--config", default=os.path.join(SITE, "support.json"))
    ap.add_argument("--out", default=SITE, help="folder to write the pages to")
    args = ap.parse_args()

    config_path = os.path.abspath(args.config)
    with open(config_path, encoding="utf-8") as f:
        config = json.load(f)
    qr_root = os.path.dirname(config_path)

    ids = [m.get("id") for m in config["methods"]]
    if len(set(ids)) != len(ids) or not all(isinstance(i, str) and re.fullmatch(r"[a-z0-9-]+", i) for i in ids):
        fail("every method needs a unique id of lowercase letters, digits and dashes")

    # Render everything first, so a bad entry leaves every page untouched.
    pages = {}
    for lang, name in PAGES.items():
        pages[name] = fill(name, MARKER, block(config, lang, qr_root), "methods")
    for lang, name in HOMES.items():
        pages[name] = fill(name, STORE, store_block(config, lang), "store")

    if args.check:
        stale = [name for name, (old, new) in pages.items() if old != new]
        if stale:
            print("support: out of date, run python3 site/support.py:", ", ".join(stale))
            sys.exit(1)
        print("support: pages match support.json")
        return

    os.makedirs(args.out, exist_ok=True)
    for name, (old, new) in pages.items():
        dest = os.path.join(args.out, name)
        if os.path.abspath(dest) == os.path.join(SITE, name) and old == new:
            continue
        with open(dest, "w", encoding="utf-8") as f:
            f.write(new)
    shown_ids = {lang: [m["id"] for m in ordered(config["methods"], config["pages"][lang]["first"])] for lang in PAGES}
    print("support: shown", json.dumps(shown_ids))


if __name__ == "__main__":
    main()
