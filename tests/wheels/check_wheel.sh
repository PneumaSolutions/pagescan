#!/usr/bin/env bash
# Install the wheel(s) in DIR (default dist) into the current Python and
# import them, as a user would. On macOS, also import each slice of a
# universal2 wheel when it can run here.
set -euo pipefail
dist="${1:-dist}"
python -m pip install --no-index --find-links "$dist" pneuma-pagescan
python -I -c "import pagescan; print('pagescan', pagescan.__version__); assert pagescan.stuck_driver_threads() == 0"
if [ "$(uname)" = Darwin ]; then
  so="$(python -I -c 'import pagescan._native as n; print(n.__file__)')"
  archs="$(lipo -archs "$so")"
  echo "slices: $archs"
  case "$archs" in *arm64*x86_64*|*x86_64*arm64*) ;; *) echo "not universal2"; exit 1;; esac
  # The Intel slice runs under Rosetta, with a Python that has an Intel slice.
  if [ -x /usr/bin/python3 ] && arch -x86_64 /usr/bin/python3 -c 'pass' 2>/dev/null; then
    tmp="$(mktemp -d)"
    python -m pip install --no-index --find-links "$dist" --target "$tmp" pneuma-pagescan
    PYTHONPATH="$tmp" arch -x86_64 /usr/bin/python3 -I -c "import sys; sys.path.insert(0, '$tmp'); import pagescan; print('x86_64 ok', pagescan.__version__)"
  else
    echo "no Intel Python here; the Intel slice was checked with lipo only"
  fi
fi
