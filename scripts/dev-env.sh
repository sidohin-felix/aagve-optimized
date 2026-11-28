#!/usr/bin/env bash
# Source this on macOS before building: `source scripts/dev-env.sh`
#
# zmq-sys builds libzmq from vendored C++ sources, which is what we want: the
# plugin .so then carries libzmq, and the validator host needs no libzmq
# package installed.
#
# On this machine, clang's own libc++ include directory
# (/Library/Developer/CommandLineTools/usr/include/c++/v1) is a stale remnant
# with a handful of headers and no <string>. clang searches it first and stops,
# so every #include in the libzmq sources fails even though the current SDK has
# a complete copy. Point CXX at a wrapper that puts the SDK copy first.
#
# Nothing here is needed on Linux, or on a macOS box with intact tools.
if [[ "$(uname -s)" == "Darwin" ]]; then
  _sdk="$(xcrun --show-sdk-path 2>/dev/null || true)"
  if [[ -f "${_sdk}/usr/include/c++/v1/string" ]] \
     && ! printf '#include <string>\nint main(){}\n' | c++ -x c++ -fsyntax-only - 2>/dev/null
  then
    _wrapper="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/.cxx-wrapper"
    cat > "$_wrapper" <<WRAP
#!/usr/bin/env bash
exec /usr/bin/c++ -nostdinc++ -isystem "${_sdk}/usr/include/c++/v1" "\$@"
WRAP
    chmod +x "$_wrapper"
    export CXX="$_wrapper"
    export CXX_aarch64_apple_darwin="$_wrapper"
    export CXX_x86_64_apple_darwin="$_wrapper"
    echo "CXX=$CXX  (working around incomplete CommandLineTools libc++ headers)"
  fi
  unset _sdk _wrapper
fi
