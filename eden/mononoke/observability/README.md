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
| `check/e2e.sh` | End-to-end check against a local deployment. |
| `check/promcheck.py` | Strict parser for the text exposition format, and the checks `e2e.sh` runs on scrapes. |
| `check/expected_on_error.txt` | Metrics the dashboard and alerts use that the end-to-end check cannot make a server export. |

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

Thresholds in `alerts.yml` are starting points: the latency alerts in
particular depend on repository size.

## Checks

    promtool check rules prometheus/alerts.yml

    check/e2e.sh --bin-dir <directory with the Mononoke binaries>

`e2e.sh` needs `monolode`, `mononoke`, `scs_server`, `git_server`,
`lfs_server`, `admin`, `testtool` and `scsc` in one directory, `git` and `sl`
on `PATH` (or named by `GIT` and `SL`), `curl` and `python3`. Set `PROMTOOL`
to a command that runs `promtool` to also check the format with it. The
header of the script lists what it checks.

When a dashboard panel or an alert uses a new metric, the check fails until a
scrape contains it. A series that only exists after an error the check cannot
cause goes in `check/expected_on_error.txt`, next to the file that defines
the stat.
