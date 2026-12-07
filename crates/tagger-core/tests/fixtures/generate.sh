#!/bin/sh
# Regenerates the fixture corpus: 0.1 s of silence per format, with no tags.
# Every file is synthesised here, so the corpus contains no third-party audio.
# Requires ffmpeg built with libmp3lame, libvorbis, libopus and libspeex.
set -eu
cd "$(dirname "$0")"

gen() {
    out=$1
    shift
    ffmpeg -nostdin -loglevel error -y -f lavfi -i anullsrc=r=44100:cl=mono -t 0.1 \
        -map_metadata -1 -fflags +bitexact -flags:a +bitexact "$@" "$out"
}

gen silence.mp3 -c:a libmp3lame -b:a 32k -write_xing 0 -id3v2_version 0
gen silence.flac -c:a flac
gen silence.ogg -c:a libvorbis -q:a 0
gen silence.opus -c:a libopus -b:a 16k
gen silence.spx -ar 16000 -c:a libspeex
gen silence.m4a -c:a aac -b:a 32k
gen silence.wav -c:a pcm_s16le
gen silence.aiff -c:a pcm_s16be
gen silence.wv -c:a wavpack
