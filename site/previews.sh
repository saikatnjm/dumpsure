#!/bin/sh
# Makes the preview picture of each text page: site/og/<page>.png. Run it after changing a heading.
#   sh site/previews.sh <a Chrome or Chromium program>
set -eu
cd "$(dirname "$0")"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
rm -rf og; mkdir og
for page in pages/*.html pages/blog/*.html; do
  name=$(echo "${page#pages/}" | sed 's/\.html$//; s#/#-#g')
  heading=$(sed -n 's/^heading: //p' "$page" | sed 's/&/\&amp;/g; s/</\&lt;/g')
  cat > "$work/p.html" <<HTML
<!doctype html><meta charset="utf-8"><style>
body{margin:0;width:1200px;height:630px;box-sizing:border-box;padding:76px 84px;display:flex;flex-direction:column;background:#f9f7f8;color:#221a1f;font-family:system-ui,"Segoe UI",Ubuntu,sans-serif;border-bottom:14px solid #7b2d5b}
.b{display:flex;align-items:center;gap:20px;font-size:38px;font-weight:680}h1{margin:auto 0;font-size:74px;line-height:1.12;letter-spacing:-.03em;text-wrap:balance}p{margin:0;font-size:30px;color:#6b5f66}
</style><div class="b"><img src="file://$PWD/../web/icon.svg" width="64" height="64">Dumpsure</div><h1>$heading</h1><p>Backups that are proven to restore. Free and open source.</p>
HTML
  "$1" --headless=new --no-sandbox --disable-gpu --hide-scrollbars --user-data-dir="$work/profile" --window-size=1200,630 --screenshot="$PWD/og/$name.png" "file://$work/p.html" 2>/dev/null
done
du -sh og
