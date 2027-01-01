#!/bin/sh
# Publish only committed files from site/ without rewriting gh-pages history.
set -eu
cd "$(git rev-parse --show-toplevel)"
git fetch origin refs/heads/gh-pages
previous=$(git rev-parse FETCH_HEAD)
tree=$(git rev-parse HEAD:site)
for path in index.html .nojekyll mark.svg sitemap.xml; do
    git cat-file -e "$tree:$path"
done
if [ "$tree" = "$(git rev-parse "$previous^{tree}")" ]; then
    echo 'The site is already up to date.'
    exit 0
fi
commit=$(git commit-tree "$tree" -p "$previous" -m "Publish site from $(git rev-parse --short HEAD)")
git push origin "$commit:refs/heads/gh-pages"
