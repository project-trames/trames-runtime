#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
cd "$(dirname "$0")/.."
output="${TRAMES_VIDEO_OUTPUT:-$PWD/target/video-guest}"
compiler="${TRAMES_VIDEO_CC:-musl-gcc}"
architecture="${TRAMES_VIDEO_ARCH:-aarch64}"
readelf="${TRAMES_VIDEO_READELF:-readelf}"
case "$architecture" in
  aarch64) stub=calls.S ;;
  amd64) stub=calls-amd64.S ;;
  *) printf 'Unsupported guest architecture: %s\n' "$architecture" >&2; exit 2 ;;
esac
headers="${TRAMES_VIDEO_HEADERS:-$(pkg-config --variable=includedir libva)}"
mkdir -p "$output/include"
# Copy only libva headers. Adding the system /usr/include to musl's search path
# would accidentally mix glibc declarations into a musl guest driver.
cp -R "$headers/va" "$output/include/"
"$compiler" -O2 -fPIC -fvisibility=hidden -shared -pthread \
  -Wall -Wextra -Werror -Wno-misleading-indentation \
  -I "$output/include" -I crates/trames-video/guest \
  crates/trames-video/guest/driver.c crates/trames-video/guest/h264.c \
  "crates/trames-video/guest/$stub" -Wl,-z,noexecstack \
  -o "$output/trames_drv_video.so"
python3 - "$output" "$architecture" "$readelf" <<'PY'
import hashlib,json,sys,subprocess
from pathlib import Path
p=Path(sys.argv[1]);driver=p/'trames_drv_video.so'
architecture=sys.argv[2];readelf=sys.argv[3]
data=driver.read_bytes();machine=62 if architecture=='amd64' else 183
if data[:7]!=b'\x7fELF\x02\x01\x01' or int.from_bytes(data[16:18],'little')!=3 or int.from_bytes(data[18:20],'little')!=machine:
    driver.unlink()
    raise SystemExit('compiler produced a library for the wrong guest ABI')
v={'arch':architecture,'elf_machine':machine,'profile':65543,'auxv_key':'0x54520009','wire_revision':2,
   'driver_init':'__vaDriverInit_1_0','experimental':True,
   'decode':'progressive H.264 8-bit 4:2:0; POC types 0/2',
   'original_bitstream_v1':{'profiles':['HEVC Main 8-bit 4:2:0','AV1 Profile 0 8-bit 4:2:0'],
      'negotiation':'vaGetLibFunc(trames_vaapi_bitstream_v1)',
      'firefox_probe':'TRAMES_VIDEO_BITSTREAM_V1=1; verified paired FFmpeg required',
      'ffmpeg':'7.1.1 with patches/ffmpeg/0001-vaapi-original-bitstream-v1.patch'},
   'parsed_h264_v1':{'capability':256,'picture_bytes':372,'matrix_bytes':224},
   'host_backends':{'apple':'VideoToolbox hardware-required','windows':'D3D11VA H.264 VLD','linux':'unavailable; decoder capabilities are zero'},
   'completion':'per-surface guest eventfd; blocking guest poll',
   'frame_export':{'operation':8,'memory_type':'DRM_PRIME_2','access':'read-only','planes':['R8','GR88'],'modifier':'LINEAR','fd_ownership':'guest files_struct'},'sha256':hashlib.sha256(driver.read_bytes()).hexdigest(),
   'needed':subprocess.check_output([readelf,'-d',str(driver)],text=True)}
v['source_sha256']={str(f):hashlib.sha256(f.read_bytes()).hexdigest()
                    for f in sorted(Path('crates/trames-video/guest').iterdir())
                    if f.suffix in ('.c','.h','.S')}
v['build_recipe_sha256']=hashlib.sha256(Path('scripts/build-video-guest.sh').read_bytes()).hexdigest()
(p/'manifest.json').write_text(json.dumps(v,indent=2)+'\n')
PY
cp LICENSE "$output/GPL-3.0.txt"
