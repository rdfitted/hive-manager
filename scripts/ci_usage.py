"""Actions usage per merged PR for a time window (#535): runs, job-minutes, full suites, same-commit reruns.

    python scripts/ci_usage.py --since 2026-12-02 --until 2026-12-05 [--repo owner/name] [--json]

Read-only; needs an authenticated GitHub CLI. Job-minutes are completed_at - started_at per job, unrounded,
over every attempt of each run; "weighted" multiplies by the private-repo runner rates (Linux 1, Windows 2,
macOS 10). Runs are selected by creation time and PRs by merge time, so per-PR ratios are window averages:
compare windows of similar length with several merged PRs each. A run counts as executed when at least one
non-plan job ran (a gated run whose suite was skipped for a draft or a PR edit is not a rerun).
"""
import argparse
import collections
import datetime as dt
import json
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

WEIGHT = {'linux': 1, 'windows': 2, 'macos': 10}
HEAVY = {'macOS Tests', 'Rust Tests', 'Render Check'}


def gh(args):
    options = dict(stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding='utf-8')
    if os.name == 'nt':
        options['creationflags'] = subprocess.CREATE_NO_WINDOW
    result = subprocess.run(['gh', *args], **options)
    if result.returncode:
        raise SystemExit(f'gh {" ".join(args[:3])} failed: {result.stderr.strip()}')
    return result.stdout


def stamp(value):
    return dt.datetime.fromisoformat(value.replace('Z', '+00:00'))


def runner_os(job):
    labels = ' '.join(job.get('labels') or []).lower()
    return 'macos' if 'macos' in labels else 'windows' if 'windows' in labels else 'linux'


def minutes(job):
    if not job.get('started_at') or not job.get('completed_at'):
        return 0.0
    return max(0.0, (stamp(job['completed_at']) - stamp(job['started_at'])).total_seconds() / 60)


def collect(repo, since, until):
    lines = gh(['api', '-X', 'GET', f'repos/{repo}/actions/runs', '-f', f'created={since}..{until}',
                '-f', 'per_page=100', '--paginate', '--jq', '.workflow_runs[]'])
    runs = [json.loads(line) for line in lines.splitlines() if line.strip()]

    def jobs(run):
        out = gh(['api', f'repos/{repo}/actions/runs/{run["id"]}/jobs?per_page=100&filter=all',
                   '--paginate', '--jq', '.jobs[]'])
        return run['id'], [json.loads(line) for line in out.splitlines() if line.strip()]

    with ThreadPoolExecutor(8) as pool:
        by_run = dict(pool.map(jobs, runs))
    if len(runs) >= 1000:
        print('warning: the runs API caps filtered listings at 1000 runs; use a shorter window', file=sys.stderr)
    merged = json.loads(gh(['pr', 'list', '--repo', repo, '--state', 'merged', '--limit', '1000',
                            '--search', f'merged:{since}..{until}', '--json', 'number,headRefName']))
    return runs, by_run, merged


def summarize(runs, by_run, merged):
    prs = max(1, len(merged))
    pr_runs = [r for r in runs if r['event'] == 'pull_request']
    conclusions = collections.Counter(r['conclusion'] or r['status'] for r in pr_runs)
    mins = collections.Counter()
    weighted = collections.Counter()
    full_suites = collections.Counter()
    unaffected = collections.Counter()
    for run in runs:
        kind = 'pull_request' if run['event'] == 'pull_request' else 'other'
        for job in by_run.get(run['id'], []):
            m = minutes(job)
            mins[(kind, run['name'])] += m
            weighted[kind] += m * WEIGHT[runner_os(job)]
            if kind == 'pull_request' and run['name'] in HEAVY and job.get('name') and not job['name'].startswith('plan'):
                if job.get('conclusion') in ('success', 'failure', 'cancelled', 'timed_out') and job.get('started_at'):
                    # The ci-plan stand-in runs a step named "... unaffected by this diff" instead of the suite.
                    stand_in = any('unaffected by this diff' in (step.get('name') or '') and
                                   step.get('conclusion') == 'success' for step in job.get('steps') or [])
                    (unaffected if stand_in else full_suites)[run['name']] += 1
    def ran(run):
        return any(job.get('started_at') and job.get('conclusion') not in (None, 'skipped')
                   and not (job.get('name') or '').startswith('plan')
                   for job in by_run.get(run['id'], []))

    # A re-run keeps the run id, so count the attempts in which a non-plan job actually ran.
    def executed_attempts(run):
        return len({job.get('run_attempt') or 1 for job in by_run.get(run['id'], [])
                    if job.get('started_at') and job.get('conclusion') not in (None, 'skipped')
                    and not (job.get('name') or '').startswith('plan')})

    executed = collections.Counter()
    for run in pr_runs:
        if ran(run):
            executed[(run['name'], run['head_sha'])] += executed_attempts(run)
    reruns = sum(count - 1 for count in executed.values())
    pr_minutes = sum(v for (kind, _), v in mins.items() if kind == 'pull_request')
    return {
        'merged_prs': len(merged),
        'pr_runs_per_merged_pr': round(len(pr_runs) / prs, 1),
        'pr_run_conclusions': dict(conclusions),
        'pr_runs_executed_per_merged_pr': round(sum(executed.values()) / prs, 1),
        'cancelled_per_merged_pr': round(conclusions.get('cancelled', 0) / prs, 1),
        'same_commit_reruns': reruns,
        'pr_job_minutes': round(pr_minutes),
        'pr_job_minutes_per_merged_pr': round(pr_minutes / prs),
        'pr_weighted_minutes_per_merged_pr': round(weighted['pull_request'] / prs),
        'other_job_minutes': round(sum(v for (kind, _), v in mins.items() if kind == 'other')),
        'heavy_full_runs_per_merged_pr': {k: round(v / prs, 1) for k, v in sorted(full_suites.items())},
        'heavy_unaffected_runs': dict(unaffected),
        'pr_minutes_by_workflow': {name: round(v) for (kind, name), v in sorted(mins.items()) if kind == 'pull_request'},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--repo', default='rdfitted/hive-manager')
    parser.add_argument('--since', required=True, help='YYYY-MM-DD, UTC (inclusive)')
    parser.add_argument('--until', default=dt.datetime.now(dt.timezone.utc).date().isoformat(),
                        help='YYYY-MM-DD, UTC (inclusive; default: today in UTC)')
    parser.add_argument('--json', action='store_true')
    args = parser.parse_args()
    summary = summarize(*collect(args.repo, args.since, args.until))
    summary['window'] = f'{args.since}..{args.until}'
    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        for key, value in summary.items():
            print(f'{key}: {value}')


if __name__ == '__main__':
    main()
