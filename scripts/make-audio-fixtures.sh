#!/bin/bash
# The tone fixtures: 2 s of a 440 Hz sine at half scale, in the two formats YouTube serves.
# YouTube's m4a is fragmented MP4 with its index (moov) first, so the fixture is too.
cd "$(dirname "$0")/../tests/fixtures/audio" || exit 1
SINE="sine=frequency=440:duration=2:sample_rate"
ffmpeg -y -loglevel error -f lavfi -i "$SINE=44100" -af volume=4 -ac 2 -c:a aac -b:a 96k \
  -movflags +frag_keyframe+empty_moov+default_base_moof -frag_duration 500000 tone.m4a
ffmpeg -y -loglevel error -f lavfi -i "$SINE=48000" -af volume=4 -ac 2 -c:a libopus -b:a 96k tone.webm
ffmpeg -y -loglevel error -f lavfi -i "$SINE=48000" -af volume=4 -ac 1 -c:a libopus -b:a 48k tone-mono.webm
# A video, whose sound lies in pieces between the picture's, with its index last.
ffmpeg -y -loglevel error -f lavfi -i "testsrc=d=2:s=320x240:r=30,noise=alls=40:allf=t" -f lavfi -i "$SINE=44100" \
  -map 0 -map 1 -c:v libx264 -preset veryfast -pix_fmt yuv420p -b:v 1600k -maxrate 1600k -bufsize 800k \
  -af volume=4 -ac 2 -c:a aac -b:a 64k tone-video.mp4
# The same tone in the front pair of 5.1, in the two formats only ffmpeg decodes for jade.
SURROUND="pan=5.1|FL=c0|FR=c0|FC=0*c0|LFE=0*c0|BL=0*c0|BR=0*c0,volume=4"
ffmpeg -y -loglevel error -f lavfi -i "$SINE=48000" -af "$SURROUND" -c:a aac -b:a 192k tone-surround.mp4
ffmpeg -y -loglevel error -f lavfi -i "$SINE=48000" -af "$SURROUND" -c:a ac3 -b:a 192k tone-ac3.mp4
ls -l | awk '{print $5, $9}'
python3 - <<'EOF'
import struct
d=open('tone.m4a','rb').read(); i=0; atoms=[]
while i+8<=len(d):
    n,t=struct.unpack('>I4s',d[i:i+8]); atoms.append(t.decode()); i+=n if n else len(d)
print('tone.m4a atoms:',' '.join(atoms))
EOF
