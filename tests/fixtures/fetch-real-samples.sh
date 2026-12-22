#!/usr/bin/env bash
# Download the CC0 / public-domain camera files used by tests/real_image_tests.rs.
# Files live in tests/fixtures/real/ (committed); this verifies them against pinned SHA-256s
# and re-downloads any that are missing.
#   RAW  : raw.pixls.us   (CC0 1.0)  https://raw.pixls.us/
#   JPEG : Wikimedia Commons, Category:CC-Zero (CC0 1.0)
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)/real"
mkdir -p "$DIR"
UA="photo-catalog-tests/0.1"

# name|sha256|url
SAMPLES='
canon_20d.CR2|db78660d48589130d99e0bc621424851eb0f84df052634fb5bc89c7a02fe7033|https://raw.pixls.us/data/Canon/EOS%2020D/IMG_3893.CR2
nikon_d70.NEF|dd6405aeb33b0cd5bf66c98ba98ccbb478a765450cfd130810e470dab8d1f4b4|https://raw.pixls.us/data/Nikon/D70/20170902_0047.NEF
sony_a100.ARW|4df7981ac4baec9648b4f106751ea4b09a6e27bc70a15f8ef09bec051fec362d|https://raw.pixls.us/data/Sony/DSLR-A100/_DSC0258.ARW
leica_m8.DNG|7fdcca2371bb07fbf9483fcb08e3b5ab093eca1ca3924cbc86d6863736c31153|https://raw.pixls.us/data/Leica/M8/L1030132.DNG
fuji_x100s.jpg|eb8b230b2efe4ab2cf4ba93fed6d447b70af5b1706d1dc7242c6bb46cc4cef28|https://upload.wikimedia.org/wikipedia/commons/3/3c/%22_The_VILLAGE_Bar%22.jpg
samsung_rot6.jpg|cad1582bdf06000657154f9a404e54741f820459d665b553f281865ce15e5783|https://upload.wikimedia.org/wikipedia/commons/f/f4/%22A_Maori_Figure_in_a_Kaitaka_Cloak%22_by_Molly_Macalister_2.jpg
canon_5d3.jpg|a87ff67ef8bb7bcf2e43b959c315b2b35520284c7d97b8ece551b9df132d1dac|https://upload.wikimedia.org/wikipedia/commons/2/23/%223B0A4581%22_Women_in_Red_Bootcamp_2023.jpg
iphone7_burst_a.jpg|4c6e3995165863f638f9c303327267ca6e557145e9667e7bb9a1e0ee8793e463|https://upload.wikimedia.org/wikipedia/commons/f/fb/%22A_Little_Help_From_Our_Friends%22_%281966%3B_Robert_Hieronimus%2C_muralist%29%2C_Venable_Avenue_and_Greenmount_Avenue_%28southeast_corner%29%2C_Baltimore%2C_MD_21218_%2825787213877%29.jpg
iphone7_burst_b.jpg|56fed4690718c3a1d003cc0e963c7aad92617e8dfb3acf82f9f87672f570de36|https://upload.wikimedia.org/wikipedia/commons/1/18/%22A_Little_Help_From_Our_Friends%22_%281966%3B_Robert_Hieronimus%2C_muralist%29%2C_Venable_Avenue_and_Greenmount_Avenue_%28southeast_corner%29%2C_Baltimore%2C_MD_21218_%2825787211717%29.jpg
'

sha() { shasum -a 256 "$1" 2>/dev/null | cut -d' ' -f1 || sha256sum "$1" | cut -d' ' -f1; }
echo "$SAMPLES" | while IFS='|' read -r name want url; do
  [ -z "$name" ] && continue
  out="$DIR/$name"
  if [ ! -f "$out" ]; then
    echo "fetching $name"
    curl -fsSL -A "$UA" --retry 3 -o "$out.part" "$url"
    mv "$out.part" "$out"
  fi
  got="$(sha "$out")"
  if [ "${want#SHA_}" = "$want" ] && [ "$got" != "$want" ]; then
    echo "checksum mismatch for $name" >&2; rm -f "$out"; exit 1
  fi
  echo "ok  $name  $got"
done
