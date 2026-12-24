#!/bin/bash
# Native Metal API preflight; no game window, input automation, or persistent files.
set -euo pipefail
umask 077

if [[ "$(uname -s)" != Darwin ]]; then
    echo "BLOCKED: native Metal preflight requires macOS" >&2
    exit 2
fi
if [[ "$(id -u)" == 0 ]]; then
    echo "BLOCKED: run as an ordinary user, not root" >&2
    exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/mir-metal-probe.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT
cat > "$work/probe.m" <<'OBJC'
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdio.h>

int main(void) {
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        NSArray<id<MTLDevice>> *devices = MTLCopyAllDevices();
        NSMutableArray<NSString *> *names = [NSMutableArray array];
        for (id<MTLDevice> candidate in devices) {
            [names addObject:candidate.name];
        }
        NSDictionary *result = @{
            @"default": device ? (id)device.name : (id)[NSNull null],
            @"devices": names,
        };
        NSData *json = [NSJSONSerialization dataWithJSONObject:result options:0 error:NULL];
        if (!json) return 1;
        fwrite(json.bytes, 1, json.length, stdout);
        fputc('\n', stdout);
        return device != nil && names.count > 0 ? 0 : 2;
    }
}
OBJC

if ! /usr/bin/xcrun --sdk macosx clang -fobjc-arc "$work/probe.m" \
    -framework Foundation -framework Metal -o "$work/metal-probe"; then
    echo "BLOCKED: macOS SDK or Objective-C compiler unavailable" >&2
    exit 2
fi
"$work/metal-probe"
