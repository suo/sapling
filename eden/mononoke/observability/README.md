# Dashboard, alert rules and checks for Mononoke metrics

Open-source Mononoke servers serve Prometheus metrics and health endpoints
when started with `--metrics-host-port`. The flags, the endpoints, the naming
scheme and the metrics are described in
[docs/6.6-metrics-and-health-endpoints.md](../docs/6.6-metrics-and-health-endpoints.md).
This directory holds what an operator loads into a monitoring stack, and the
checks that keep it in step with what the servers export.

| File | What it is |
|---|---|
| `grafana/mononoke-overview.json` | Grafana dashboard: requests, errors and latency by server and method; pushes and clones; blobstore and SQL activity; process CPU, memory and file descriptors. |
| `prometheus/alerts.yml` | Prometheus alert rules. |
| `prometheus/alerts_test.yml` | Tests of the alert rules, for `promtool test rules`. |
| `check/rules.sh` | Checks the alert rules and runs their tests. |
| `check/e2e.sh` | End-to-end check against a local deployment. |
| `check/lock_sqlite.py` | Makes SQLite databases fail for other processes; `e2e.sh` uses it to fail the storage. |
| `check/promcheck.py` | Strict parser for the text exposition format, and the checks `e2e.sh` runs on scrapes. |
| `check/expected_on_error.txt` | Metrics the dashboard and alerts use that the end-to-end check cannot make a server export. |
| `check/deployment_specific.txt` | Metrics the dashboard and alerts use that only some deployments export: the source control service, SQLite metadata, MySQL metadata. |

## Using the dashboard and the alerts

Scrape each server's `/metrics` with a job whose name starts with `mononoke`
(the alert rules select `job=~"mononoke.*"`; change the selector if the jobs
are named otherwise):

```yaml
scrape_configs:
  - job_name: mononoke
    static_configs:
      - targets: ["slapi.example:9090", "git.example:9090", "scs.example:9090"]
rule_files:
  - alerts.yml
```

Import `grafana/mononoke-overview.json` into Grafana and pick the Prometheus
data source. The `Job` variable selects the scrape jobs to show.

The source control service row of the dashboard and the two `MononokeScs...`
rules are optional: they need `scs_server` among the targets, which the Helm
chart does not run, and show and fire nothing without it. The "SQL queries per
second" panel draws statements per database with MySQL metadata and queries
per shard with SQLite metadata; a deployment exports one of the two.

Thresholds in `alerts.yml` are starting points: the latency alerts and the
SQL error rate in particular depend on the deployment. The header of the file
says how fast each kind of rule fires. `MononokeTargetsMissing` fires when no
Mononoke target is known at all; to notice a single job disappearing, add a
rule per job: `absent(up{job="<name>"})`.

## Checks

    check/rules.sh

    check/e2e.sh --bin-dir <directory with the Mononoke binaries>

`rules.sh` runs `promtool check rules` and `promtool test rules`. It needs
`promtool` on `PATH`, or `PROMTOOL_IMAGE` set to a Prometheus container image
to run it from. When an alert rule changes, change `alerts_test.yml` with it:
each test feeds the rules a failure and says when they must fire.

`e2e.sh` needs `monolode`, `mononoke`, `scs_server`, `git_server`,
`lfs_server`, `admin`, `testtool` and `scsc` in one directory, `git` and `sl`
on `PATH` (or named by `GIT` and `SL`), `curl` and `python3`. With `promtool`
available as for `rules.sh`, it also checks the format with it and runs
`rules.sh`. The header of the script lists what it checks.

When a dashboard panel or an alert uses a new metric, the check fails until a
scrape contains it. A series that only exists after an error the check cannot
cause goes in `check/expected_on_error.txt`, next to the file that defines
the stat. A series that only some deployments export goes in
`check/deployment_specific.txt` with the kind of deployment; `e2e.sh`, whose
deployment has SQLite metadata and runs `scs_server`, does not require the
ones of a MySQL deployment. To check the names against scrapes of a
deployment of the Helm chart:

    check/promcheck.py names --scrape <scrapes> \
      --used grafana/mononoke-overview.json prometheus/alerts.yml \
      --expected-on-error check/expected_on_error.txt \
      --deployment-specific check/deployment_specific.txt --without scs sqlite
