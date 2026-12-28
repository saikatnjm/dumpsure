#!/bin/sh
# Puts the site together: the landing page, plus a demo made of the program's own page.
#   sh site/build.sh _site
set -eu
out=$1
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out/demo"
cp "$here"/* "$out/"
rm "$out/build.sh"
mv "$out/demo.js" "$out/demo/demo.js"
cp "$here"/../web/icon.svg "$here"/../web/signature.js "$out/"
cp "$here"/../web/* "$out/demo/"
# The program serves its page from "/", the demo sits in a folder.
sed -i 's#="/#="#g; s#<script type="module"#<meta name="robots" content="noindex">\n<script src="demo.js"></script>\n&#' "$out/demo/index.html"
sed -i "s#'/icon.svg'#'icon.svg'#g" "$out/demo/app.js"
