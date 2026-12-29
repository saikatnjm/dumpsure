#!/bin/sh
# Puts the site together: the landing page, a demo made of the program's own page,
# the text pages (compare, blog) and the sitemap.
#   sh site/build.sh _site
set -eu
out=$1
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out/demo"
for f in "$here"/*; do [ -d "$f" ] || cp "$f" "$out/"; done
rm "$out/build.sh" "$out/pages.py" "$out/previews.sh"
cp -r "$here/og" "$out/"
mv "$out/demo.js" "$out/demo/demo.js"
cp "$here"/../web/icon.svg "$here"/../web/signature.js "$out/"
cp "$here"/../web/* "$out/demo/"
# The program serves its page from "/", the demo sits in a folder.
sed -i 's#="/#="#g; s#<script type="module"#<meta name="robots" content="noindex">\n<script src="demo.js"></script>\n&#' "$out/demo/index.html"
sed -i "s#'/icon.svg'#'icon.svg'#g" "$out/demo/app.js"
python3 "$here/pages.py" "$out"
