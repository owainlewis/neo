"""Run the conformance suite against one neo binary and report a pass rate.

    python3 -m neoconf.runner --bin /path/to/neo [--tier headless|interactive|all] [-k substring] [-v]
"""

import argparse
import json
import os
import subprocess
import sys
import time
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TIERS = {"headless": ["tests"], "interactive": [os.path.join("tests_interactive")]}


class _Result(unittest.TextTestResult):
    def __init__(self, *a, **kw):
        super().__init__(*a, **kw)
        self.passed = []

    def addSuccess(self, test):
        super().addSuccess(test)
        self.passed.append(test)


def _filter(suite, needle):
    out = unittest.TestSuite()
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            out.addTest(_filter(item, needle))
        elif needle in item.id():
            out.addTest(item)
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="path to the neo binary under test")
    ap.add_argument("--tier", default="headless", choices=["headless", "interactive", "all"])
    ap.add_argument("-k", dest="needle", default="", help="only run tests whose id contains this")
    ap.add_argument("-v", dest="verbose", action="store_true")
    ap.add_argument("--json", dest="json_out", default="", help="write a machine-readable summary here")
    args = ap.parse_args(argv)

    binary = os.path.abspath(args.bin)
    if not (os.path.isfile(binary) and os.access(binary, os.X_OK)):
        print("conformance: %s is not an executable file" % binary, file=sys.stderr)
        return 2
    os.environ["NEO_BIN"] = binary
    sys.path.insert(0, ROOT)

    loader = unittest.TestLoader()
    suite = unittest.TestSuite()
    tiers = ["headless", "interactive"] if args.tier == "all" else [args.tier]
    for tier in tiers:
        for d in TIERS[tier]:
            start = os.path.join(ROOT, d)
            if os.path.isdir(start):
                suite.addTest(loader.discover(start, pattern="test_*.py", top_level_dir=ROOT))
    if args.needle:
        suite = _filter(suite, args.needle)

    try:
        version = subprocess.run([binary, "--version"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 timeout=30).stdout.decode("utf-8", "replace").strip()
    except Exception as e:  # the suite itself will report the details
        version = "unknown (%s)" % e
    print("conformance: binary %s (%s), tier %s" % (binary, version, args.tier))

    started = time.monotonic()
    runner = unittest.TextTestRunner(resultclass=_Result, verbosity=2 if args.verbose else 1)
    result = runner.run(suite)
    elapsed = time.monotonic() - started

    failed = len(result.failures) + len(result.errors) + len(result.unexpectedSuccesses)
    passed = len(result.passed)
    skipped = len(result.skipped)
    total = passed + failed
    rate = (100.0 * passed / total) if total else 0.0
    print("conformance: %d/%d passed (%.1f%%), %d not applicable, %.1fs" % (passed, total, rate, skipped, elapsed))
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump({"binary": binary, "version": version, "tier": args.tier, "passed": passed,
                       "failed": failed, "total": total, "not_applicable": skipped, "pass_rate": rate,
                       "seconds": elapsed,
                       "failures": sorted(t.id() for t, _ in result.failures + result.errors)}, f, indent=2)
            f.write("\n")
    return 0 if failed == 0 and total > 0 else 1


if __name__ == "__main__":
    sys.exit(main())
