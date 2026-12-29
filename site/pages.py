"""Makes the text pages: puts each file of site/pages into the frame of the landing page, then writes the sitemap.

Each file starts with "name: value" lines, then an empty line, then its text as HTML.
"""
import datetime, html, json, pathlib, re, sys

HOME = "https://saikatnjm.github.io/dumpsure/"
out, here = pathlib.Path(sys.argv[1]), pathlib.Path(__file__).parent
landing = (here / "index.html").read_text()
icons = re.search(r"<svg hidden.*?</svg>\n", landing, re.S).group()
header = re.search(r"<header>.*?</header>", landing, re.S).group()
footer = re.search(r"<footer>.*?</footer>", landing, re.S).group()


def day(iso):
    d = datetime.date.fromisoformat(iso)
    return f"{d.day} {d:%B %Y}"


def read(path):
    head, body = path.read_text().split("\n\n", 1)
    page = dict(line.split(": ", 1) for line in head.splitlines())
    name = path.relative_to(here / "pages").as_posix()
    page |= {"body": body, "file": name, "url": HOME + name.removesuffix("index.html"), "up": "../" * name.count("/")}
    return page


def data(value):
    return f'<script type="application/ld+json">{json.dumps(value, ensure_ascii=False)}</script>'


def links(some, up):
    return '<ul class="know">' + "".join(f'<li><a href="{up}{q["file"]}">{html.escape(q["heading"])}</a></li>' for q in some) + "</ul>\n"


def picture(p):
    """The preview shown when a link is shared. site/previews.sh makes them."""
    name = "og/" + p["file"].removesuffix(".html").replace("/", "-") + ".png"
    return HOME + (name if (here / name).exists() else "og-image.png")


def frame(p, posts, guides):
    up, post = p["up"], "date" in p and p["file"].startswith("blog/") and p["file"] != "blog/index.html"
    e = {k: html.escape(p[k]) for k in ("title", "description")}
    trail = [("Dumpsure", HOME)] + ([("Blog", HOME + "blog/")] if post else []) + [(p["short"], p["url"])]
    marks = [data({"@context": "https://schema.org", "@type": "BreadcrumbList", "itemListElement": [
        {"@type": "ListItem", "position": i, "name": n, "item": u} for i, (n, u) in enumerate(trail, 1)]})]
    if post:
        marks.append(data({"@context": "https://schema.org", "@type": "BlogPosting", "headline": p["heading"], "description": p["description"],
            "datePublished": p["date"], "dateModified": p.get("updated", p["date"]), "url": p["url"], "image": picture(p),
            "author": {"@type": "Organization", "name": "Dumpsure", "url": HOME}}))
    body = p["body"]
    if p["file"] == "blog/index.html":
        body += '<ul class="posts">' + "".join(
            f'<li><a href="{q["file"][5:]}"><h2>{html.escape(q["heading"])}</h2><p>{html.escape(q["description"])}</p><span class="soft">{day(q["date"])}</span></a></li>' for q in posts) + "</ul>\n"
    if p["file"] == "blog/index.html":
        body += '<h2>More guides and comparisons</h2>\n' + links(guides, up)
    if p in guides:
        body += "<h2>Read next</h2>\n" + links([q for q in guides + posts if q is not p and f'href="{q["file"]}"' not in body][:4], up)
    if post:
        others = [q for q in posts if q is not p]
        body += "<h2>Read next</h2>\n" + links(others, up)
    body = re.sub(r"<pre>(.*?)</pre>", r'<div class="code"><pre tabindex="0">\1</pre><button class="copy">Copy</button></div>', body, flags=re.S)
    crumbs = " › ".join(f'<a href="{up}{u.removeprefix(HOME) or "./"}">{n}</a>' for n, u in trail[:-1])
    when = f'<p class="soft">{day(p["date"])}</p>\n' if post else ""
    def move(part):
        # Links of the frame are written for the landing page. Those to icons stay.
        def fix(m):
            to = m[2]
            if to.startswith("#"):
                return m[0] if f'id="{to[1:]}"' in icons else f'{m[1]}="{up or "./"}{to}"'
            return f'{m[1]}="{up}{to}"'
        return re.sub(r'(href|src)="(?!https?:)([^"]*)"', fix, part)

    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{e["title"]}</title>
<meta name="description" content="{e["description"]}">
<link rel="canonical" href="{p["url"]}">
<meta property="og:type" content="{"article" if post else "website"}">
<meta property="og:site_name" content="Dumpsure">
<meta property="og:title" content="{e["title"]}">
<meta property="og:description" content="{e["description"]}">
<meta property="og:url" content="{p["url"]}">
<meta property="og:image" content="{picture(p)}">
<meta name="twitter:card" content="summary_large_image">
<link rel="icon" href="{up}icon.svg" type="image/svg+xml">
<link rel="stylesheet" href="{up}site.css">
<script src="{up}site.js"></script>
<script src="{up}signature.js" defer></script>
{chr(10).join(marks)}
</head>
<body>
{icons}
{move(header)}

<main id="top" class="text{" wide" if p["file"] == "compare.html" else ""}">
<p class="crumb">{crumbs} › {html.escape(p["short"])}</p>
<h1>{html.escape(p["heading"])}</h1>
{when}{body}</main>

{move(footer)}
</body>
</html>
"""


pages = [read(f) for f in sorted((here / "pages").rglob("*.html"))]
posts = sorted((p for p in pages if p["file"].startswith("blog/") and p["file"] != "blog/index.html"), key=lambda p: (p["date"], -int(p["order"])), reverse=True)
guides = sorted((p for p in pages if "/" not in p["file"] and "order" in p), key=lambda p: int(p["order"]))
for p in pages:
    (out / p["file"]).parent.mkdir(parents=True, exist_ok=True)
    (out / p["file"]).write_text(frame(p, posts, guides))
stamps = [(HOME, max(p.get("updated", p["date"]) for p in pages))] + [(p["url"], p.get("updated", p["date"])) for p in pages]
(out / "sitemap.xml").write_text('<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'
    + "".join(f"<url><loc>{u}</loc><lastmod>{d}</lastmod></url>\n" for u, d in stamps) + "</urlset>\n")
