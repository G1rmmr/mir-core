#!/usr/bin/env python3
"""Read-only Actions timing and runner report; uses the caller's existing gh login."""

import argparse
from datetime import datetime
import json
import subprocess


def api(path, paginate=False):
    command = ["gh", "api", path]
    if paginate:
        command += ["--paginate", "--slurp"]
    return json.loads(subprocess.check_output(command, text=True))


def duration(start, end):
    if not start or not end:
        return "-"
    seconds = int((datetime.fromisoformat(end.replace("Z", "+00:00"))
                   - datetime.fromisoformat(start.replace("Z", "+00:00"))).total_seconds())
    if seconds < 0:
        return "-"  # host clock skew, not a negative duration
    return f"{seconds // 60}m {seconds % 60:02d}s"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", help="owner/repository")
    parser.add_argument("run", type=int, nargs="?", help="Actions run ID")
    parser.add_argument("--runners", action="store_true", help="list runner state (requires repo admin access)")
    args = parser.parse_args()
    root = f"repos/{args.repo}/actions"
    if args.runners:
        runners = [r for page in api(f"{root}/runners?per_page=100", True)
                   for r in page["runners"]]
        for runner in runners:
            print(f"{runner['os']}: {runner['status']}, {'busy' if runner['busy'] else 'idle'}")
        print(f"Total registered self-hosted runners: {len(runners)}")
    if args.run is not None:
        run = api(f"{root}/runs/{args.run}")
        print(f"{run['name']} | {run['head_sha']} | {run['status']} | {run['conclusion'] or '-'}")
        print(f"{'Job':55} {'Status':16} {'Start lag*':12} {'Job time':12}")
        for page in api(f"{root}/runs/{args.run}/jobs?per_page=100", True):
            for job in page["jobs"]:
                result = job["conclusion"] or job["status"]
                # GitHub sometimes sets started_at to the enqueue time for a
                # queued/waiting job; do not present that as runner assignment.
                start = (job["started_at"] if job["status"] in ("in_progress", "completed")
                         and result != "skipped" else None)
                end = job["completed_at"] if job["status"] == "completed" else None
                print(f"{job['name']:55} {result:16} "
                      f"{duration(run['created_at'], start):12} {duration(start, end):12}")
        print("* Run creation to job start includes queueing AND prerequisite jobs.")
        print("Inspect failed job logs before rerunning; never retry an assertion failure automatically.")
    elif not args.runners:
        parser.error("supply a run ID or --runners")


if __name__ == "__main__":
    main()
