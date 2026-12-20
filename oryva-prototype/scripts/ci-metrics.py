"""Report GitHub job/step timestamps for one attempt, excluding the reporting job."""
import json
import os
import subprocess
from collections import Counter
from datetime import datetime


def api(endpoint):
    repo = os.environ["GITHUB_REPOSITORY"]
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{repo}/actions/{endpoint}"]))


def seconds(item):
    return int((datetime.fromisoformat(item["completed_at"]) -
                datetime.fromisoformat(item["started_at"])).total_seconds())


def stage(name):
    if name.startswith(("Post Restore", "Save ")):
        return "Save"
    if name.startswith("Restore "):
        return "Restore"
    if name.startswith(("Install ", "Detect ", "Run dtolnay/", "Run actions/setup-node",
                        "Run ilammy/", "Identify Rust")):
        return "Setup"
    if name.startswith(("Compile ", "Build ", "Check platform")):
        return "Compile"
    if name.startswith(("Test ", "Run Rust", "Verify ", "Exercise ", "Launch ", "Profile ",
                        "Maximize ", "Compare ", "Capture ")):
        return "Tests"
    if name.startswith("Package "):
        return "Package"
    if name.startswith("Upload "):
        return "Upload"
    return "Other"


def report(jobs):
    columns = ["Setup", "Restore", "Compile", "Tests", "Package", "Upload", "Save", "Other"]
    print("### Native CI · seconds per stage")
    print("| Job | Result | " + " | ".join(columns) + " | Job seconds |")
    print("|---|---|" + "---:|" * (len(columns) + 1))
    hits = restores = total = 0
    for job in jobs:
        if not job["completed_at"] or not job["started_at"] or job["conclusion"] == "skipped":
            continue
        times = Counter()
        for step in job["steps"]:
            if step["conclusion"] == "skipped" or not step["started_at"] or not step["completed_at"]:
                continue
            name = step["name"]
            times[stage(name)] += seconds(step)
            if step["conclusion"] == "success":
                restores += name.startswith("Restore Rust ")
                hits += name.startswith("Rust ") and name.endswith(" exact hit")
        elapsed = seconds(job)
        total += elapsed
        print(f"| {job['name']} | {job['conclusion']} | " +
              " | ".join(str(times[key]) for key in columns) + f" | {elapsed} |")
    print(f"\nRunner time: **{total / 60:.2f} min** (sum of jobs, excluding metrics; not billed minutes).")
    print("Job totals include runner overhead. Tests include smoke checks and screenshots.")
    if restores:
        print(f"\nRust exact hits: **{hits}/{restores} ({hits / restores:.1%})**. Partial restores count as misses.")


if __name__ == "__main__":
    run = os.environ["GITHUB_RUN_ID"]
    attempt = os.environ["GITHUB_RUN_ATTEMPT"]
    report(api(f"runs/{run}/attempts/{attempt}/jobs?per_page=100")["jobs"])
    usage = api("cache/usage")
    size = usage["active_caches_size_in_bytes"] / 2**30
    print(f"\nRepository caches: {usage['active_caches_count']} entries, {size:.2f} GiB.")
    if size >= 8:
        print("\n**Cache review:** above the 8 GiB warning threshold. Check eviction and hit rates.")
