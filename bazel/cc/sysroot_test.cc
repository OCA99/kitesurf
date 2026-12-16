// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license: https://opensource.org/licenses/Apache-2.0

#include <string>
#include <unistd.h>

#if defined(__linux__)
static_assert(__clang_major__ == 22);
// Chromium lowers the feature level advertised by Bullseye's 2.31 headers.
// A host header search would otherwise pass a simple compile-and-link smoke test.
static_assert(__GLIBC__ == 2 && __GLIBC_MINOR__ == 26);
static_assert(_LIBCPP_VERSION >= 220000);
#elif defined(__APPLE__)
#include <TargetConditionals.h>
static_assert(TARGET_OS_OSX && TARGET_CPU_ARM64);
#else
#error Unsupported native platform
#endif

int main() {
  return std::to_string(getpid()).empty();
}
