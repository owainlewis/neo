"""Run the conformance suite against one neo binary and report a pass rate.

    python3 -m neoconf.runner --bin /path/to/neo [--tier headless|interactive|all] [-k substring] [-v]
"""

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import time
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TIERS = {"headless": ["tests"], "interactive": [os.path.join("tests_interactive")]}


def _flatten(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from _flatten(item)
        else:
            yield item


def _is_serial(test):
    method = getattr(test, getattr(test, "_testMethodName", ""), None)
    return bool(getattr(method, "_serial", False))


def _run_one(test):
    """Run one test in isolation and return (test, outcome, detail)."""
    result = unittest.TestResult()
    test.run(result)
    if result.failures or result.errors or result.unexpectedSuccesses:
        detail = "".join(tb for _, tb in result.failures + result.errors) or "unexpected success"
        return test, "fail", detail
    if result.skipped:
        return test, "skip", result.skipped[0][1]
    return test, "pass", ""


def _run_all(tests, jobs, verbose):
    """Run tests on a thread pool; timing-sensitive ones run alone afterwards."""
    parallel = [t for t in tests if not _is_serial(t)]
    serial = [t for t in tests if _is_serial(t)]
    outcomes = []

    def record(item):
        outcomes.append(item)
        test, outcome, _ = item
        if verbose:
            print("%s ... %s" % (test.id(), {"pass": "ok", "fail": "FAIL", "skip": "n/a"}[outcome]), flush=True)
        else:
            sys.stdout.write({"pass": ".", "fail": "F", "skip": "s"}[outcome])
            sys.stdout.flush()

    if jobs > 1:
        with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
            for item in pool.map(_run_one, parallel):
                record(item)
    else:
        for t in parallel:
            record(_run_one(t))
    for t in serial:
        record(_run_one(t))
    if not verbose:
        print()
    return outcomes


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="path to the neo binary under test")
    ap.add_argument("--tier", default="headless", choices=["headless", "interactive", "all"])
    ap.add_argument("-k", dest="needle", default="", help="only run tests whose id contains this")
    ap.add_argument("-v", dest="verbose", action="store_true")
    ap.add_argument("-j", "--jobs", type=int, default=4,
                    help="tests to run at once (default 4); timing-sensitive tests always run alone")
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
    outcomes = _run_all(list(_flatten(suite)), max(1, args.jobs), args.verbose)
    elapsed = time.monotonic() - started

    failures = [(t, d) for t, o, d in outcomes if o == "fail"]
    for test, detail in failures:
        print("=" * 70)
        print("FAIL: %s" % test.id())
        print("-" * 70)
        print(detail.rstrip())
    failed = len(failures)
    passed = sum(1 for _, o, _ in outcomes if o == "pass")
    skipped = sum(1 for _, o, _ in outcomes if o == "skip")
    total = passed + failed
    rate = (100.0 * passed / total) if total else 0.0
    print("conformance: %d/%d passed (%.1f%%), %d not applicable, %.1fs" % (passed, total, rate, skipped, elapsed))
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump({"binary": binary, "version": version, "tier": args.tier, "passed": passed,
                       "failed": failed, "total": total, "not_applicable": skipped, "pass_rate": rate,
                       "seconds": elapsed,
                       "failures": sorted(t.id() for t, _ in failures)}, f, indent=2)
            f.write("\n")
    return 0 if failed == 0 and total > 0 else 1


if __name__ == "__main__":
    sys.exit(main())
