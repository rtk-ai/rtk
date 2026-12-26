# RTK Token Savings Audit Guide

Complete guide to analyzing your rtk token savings with temporal breakdowns and data exports.

## Overview

The `rtk gain` command provides comprehensive analytics for tracking your token savings across time periods.

**Database Location**: `~/.local/share/rtk/history.db`
**Retention Policy**: 90 days
**Scope**: Global across all projects, worktrees, and Claude sessions

## Quick Reference

```bash
# Default summary view
rtk gain

# Temporal breakdowns
rtk gain --daily          # All days since tracking started
rtk gain --weekly         # Aggregated by week
rtk gain --monthly        # Aggregated by month
rtk gain --all            # Show all breakdowns at once

# Export formats
rtk gain --all --format json > savings.json
rtk gain --all --format csv > savings.csv

# Combined flags
rtk gain --graph --history --quota    # Classic view with extras
rtk gain --daily --weekly --monthly   # Multiple breakdowns

# Reset all tracking data
rtk gain --reset          # prompts [y/N] before deleting
rtk gain --reset --yes    # skip prompt (CI/scripts)
```

## Command Options

### Temporal Flags

| Flag | Description | Output |
|------|-------------|--------|
| `--daily` | Day-by-day breakdown | All days with full metrics |
| `--weekly` | Week-by-week breakdown | Aggregated by Monday-Sunday weeks |
| `--monthly` | Month-by-month breakdown | Aggregated by calendar month |
| `--all` | All time breakdowns | Daily + Weekly + Monthly combined |

### Classic Flags (still available)

| Flag | Description |
|------|-------------|
| `--graph` | ASCII graph of last 30 days |
| `--history` | Recent 10 commands |
| `--quota` | Monthly quota analysis (Pro/5x/20x tiers) |
| `--tier <TIER>` | Quota tier: pro, 5x, 20x (default: 20x) |

### Reset Flag

| Flag | Description |
|------|-------------|
| `--reset` | Permanently delete all tracking data (commands + parse failures) |
| `--yes` | Skip the confirmation prompt (for CI/scripts) |

> **Warning**: `--reset` is irreversible. It clears both the `commands` and `parse_failures` tables atomically. A `[y/N]` confirmation prompt is shown by default. In non-interactive environments (piped stdin), it defaults to `N` unless `--yes` is passed.

### Export Formats

| Format | Flag | Use Case |
|--------|------|----------|
| `text` | `--format text` (default) | Terminal display |
| `json` | `--format json` | Programmatic analysis, APIs |
| `csv` | `--format csv` | Excel, data analysis, plotting |

## Output Examples

All values below are illustrative.

### Daily Breakdown

```
D Daily Breakdown (3 days)
══════════════════════════════════════════════════════════════════════════
Date            Cmds      Input     Output      Saved   Save%     Time
──────────────────────────────────────────────────────────────────────────
2026-01-01       100     500.0K     100.0K     400.0K   80.0%     20ms
2026-01-02       100     500.0K     100.0K     400.0K   80.0%     30ms
2026-01-03       100     500.0K     100.0K     400.0K   80.0%     40ms
──────────────────────────────────────────────────────────────────────────
TOTAL            300       1.5M     300.0K       1.2M   80.0%     30ms
```

**Metrics explained:**
- **Cmds**: Number of rtk commands executed
- **Input**: Estimated tokens from raw command output
- **Output**: Estimated tokens after rtk filtering
- **Saved**: Input - Output (tokens prevented from reaching LLM)
- **Save%**: Percentage reduction (Saved / Input × 100)
- **Time**: Average execution time per timed command

### Weekly Breakdown

```
W Weekly Breakdown (1 week)
══════════════════════════════════════════════════════════════════════════════════
Week                      Cmds      Input     Output      Saved   Save%     Time
──────────────────────────────────────────────────────────────────────────────────
12-29 → 01-04              300       1.5M     300.0K       1.2M   80.0%     30ms
──────────────────────────────────────────────────────────────────────────────────
TOTAL                      300       1.5M     300.0K       1.2M   80.0%     30ms
```

**Week definition**: Monday to Sunday.

### Monthly Breakdown

```
M Monthly Breakdown (1 month)
══════════════════════════════════════════════════════════════════════════
Month         Cmds      Input     Output      Saved   Save%     Time
──────────────────────────────────────────────────────────────────────────
2026-01        300       1.5M     300.0K       1.2M   80.0%     30ms
──────────────────────────────────────────────────────────────────────────
TOTAL          300       1.5M     300.0K       1.2M   80.0%     30ms
```

**Month format**: YYYY-MM (calendar month)

### JSON Export

```json
{
  "summary": {
    "total_commands": 300,
    "total_input": 1500000,
    "total_output": 300000,
    "total_saved": 1200000,
    "avg_savings_pct": 80.0
  },
  "daily": [
    {
      "date": "2026-01-01",
      "commands": 100,
      "input_tokens": 500000,
      "output_tokens": 100000,
      "saved_tokens": 400000,
      "savings_pct": 80.0
    }
  ],
  "weekly": [...],
  "monthly": [...]
}
```

**Use cases:**
- API integration
- Custom dashboards
- Automated reporting
- Data pipeline ingestion

### CSV Export

```csv
# Daily Data
date,commands,input_tokens,output_tokens,saved_tokens,savings_pct,total_time_ms,avg_time_ms
2026-01-01,100,500000,100000,400000,80.00,2000,20
2026-01-02,100,500000,100000,400000,80.00,3000,30
2026-01-03,100,500000,100000,400000,80.00,4000,40

# Weekly Data
week_start,week_end,commands,input_tokens,output_tokens,saved_tokens,savings_pct,total_time_ms,avg_time_ms
2025-12-29,2026-01-04,300,1500000,300000,1200000,80.00,9000,30

# Monthly Data
month,commands,input_tokens,output_tokens,saved_tokens,savings_pct,total_time_ms,avg_time_ms
2026-01,300,1500000,300000,1200000,80.00,9000,30
```

**Use cases:**
- Excel analysis
- Python/R data science
- Google Sheets dashboards
- Matplotlib/seaborn plotting

## Analysis Workflows

### Weekly Progress Tracking

```bash
# Generate weekly report every Monday
rtk gain --weekly --format csv > reports/week-$(date +%Y-%W).csv

# Compare this week vs last week
rtk gain --weekly | tail -3
```

### Monthly Cost Analysis

```bash
# Export monthly data for budget review
rtk gain --monthly --format json | jq '.monthly[] |
  {month, saved_tokens, quota_pct: (.saved_tokens / 6000000 * 100)}'
```

### Data Science Analysis

```python
import pandas as pd
import subprocess

# Get CSV data
result = subprocess.run(['rtk', 'gain', '--all', '--format', 'csv'],
                       capture_output=True, text=True)

# Parse daily data
lines = result.stdout.split('\n')
daily_start = lines.index('# Daily Data') + 2
daily_end = lines.index('', daily_start)
daily_df = pd.read_csv(pd.StringIO('\n'.join(lines[daily_start:daily_end])))

# Plot savings trend
daily_df['date'] = pd.to_datetime(daily_df['date'])
daily_df.plot(x='date', y='savings_pct', kind='line')
```

### Excel Analysis

1. Export CSV: `rtk gain --all --format csv > rtk-data.csv`
2. Open in Excel
3. Create pivot tables:
   - Daily trends (line chart)
   - Weekly totals (bar chart)
   - Savings % distribution (histogram)

### Dashboard Creation

```bash
# Generate dashboard data daily via cron
0 0 * * * rtk gain --all --format json > /var/www/dashboard/rtk-stats.json

# Serve with static site
cat > index.html <<'EOF'
<script src="https://cdn.jsdelivr.net/npm/chart.js"></script>
<canvas id="savings"></canvas>
<script>
fetch('rtk-stats.json')
  .then(r => r.json())
  .then(data => {
    new Chart(document.getElementById('savings'), {
      type: 'line',
      data: {
        labels: data.daily.map(d => d.date),
        datasets: [{
          label: 'Daily Savings %',
          data: data.daily.map(d => d.savings_pct)
        }]
      }
    });
  });
</script>
EOF
```

## Understanding Token Savings

### Token Estimation

`rtk gain` estimates tokens as `bytes / 4`; RTK ships no tokenizer. The same estimator is applied to raw and filtered output, so the percentage is reliable; the absolute token counts are approximate and will not match your provider's billing.

### Savings Calculation

```
Input Tokens    = estimate_tokens(raw_command_output)
Output Tokens   = estimate_tokens(rtk_filtered_output)
Saved Tokens    = Input - Output
Savings %       = (Saved / Input) × 100
```

`Savings %` is a bash output byte ratio. Those bytes are one contributor to input tokens, and input tokens are only part of a bill that also counts output tokens.

## Database Management

### Inspect Raw Data

```bash
# Location
ls -lh ~/.local/share/rtk/history.db

# Schema
sqlite3 ~/.local/share/rtk/history.db ".schema"

# Recent records
sqlite3 ~/.local/share/rtk/history.db \
  "SELECT timestamp, rtk_cmd, saved_tokens FROM commands
   ORDER BY timestamp DESC LIMIT 10"

# Total database size
sqlite3 ~/.local/share/rtk/history.db \
  "SELECT COUNT(*),
          SUM(saved_tokens) as total_saved,
          MIN(DATE(timestamp)) as first_record,
          MAX(DATE(timestamp)) as last_record
   FROM commands"
```

### Backup & Restore

```bash
# Backup
cp ~/.local/share/rtk/history.db ~/backups/rtk-history-$(date +%Y%m%d).db

# Restore
cp ~/backups/rtk-history-YYYYMMDD.db ~/.local/share/rtk/history.db

# Export for migration
sqlite3 ~/.local/share/rtk/history.db .dump > rtk-backup.sql
```

### Cleanup

```bash
# Manual cleanup (older than 90 days)
sqlite3 ~/.local/share/rtk/history.db \
  "DELETE FROM commands WHERE timestamp < datetime('now', '-90 days')"

# Reset all data
rm ~/.local/share/rtk/history.db
# Next rtk command will recreate database
```

## Integration Examples

### GitHub Actions CI/CD

```yaml
# .github/workflows/rtk-stats.yml
name: RTK Stats Report
on:
  schedule:
    - cron: '0 0 * * 1'  # Weekly on Monday
jobs:
  stats:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v3
      - name: Install rtk
        run: cargo install --git https://github.com/rtk-ai/rtk rtk
      - name: Generate report
        run: |
          rtk gain --weekly --format json > stats/week-$(date +%Y-%W).json
      - name: Commit stats
        run: |
          git add stats/
          git commit -m "Weekly rtk stats"
          git push
```

### Slack Bot

```python
import subprocess
import json
import requests

def send_rtk_stats():
    result = subprocess.run(['rtk', 'gain', '--format', 'json'],
                           capture_output=True, text=True)
    data = json.loads(result.stdout)

    message = f"""
    📊 *RTK Token Savings Report*

    Total Saved: {data['summary']['total_saved']:,} tokens
    Savings Rate: {data['summary']['avg_savings_pct']:.1f}%
    Commands: {data['summary']['total_commands']}
    """

    requests.post(SLACK_WEBHOOK_URL, json={'text': message})
```

## Troubleshooting

### No data showing

```bash
# Check if database exists
ls -lh ~/.local/share/rtk/history.db

# Check record count
sqlite3 ~/.local/share/rtk/history.db "SELECT COUNT(*) FROM commands"

# Run a tracked command to generate data
rtk git status
```

### Export fails

```bash
# Check for pipe errors
rtk gain --format json 2>&1 | tee /tmp/rtk-debug.log | jq .
```

### Incorrect statistics

Token estimation is a heuristic. For precise measurements:

```bash
# Install tiktoken
pip install tiktoken

# Validate estimation
rtk git status > output.txt
python -c "
import tiktoken
enc = tiktoken.get_encoding('cl100k_base')
text = open('output.txt').read()
print(f'Actual tokens: {len(enc.encode(text))}')
print(f'rtk estimate: {len(text) // 4}')
"
```

## Best Practices

1. **Regular Exports**: `rtk gain --all --format json > monthly-$(date +%Y%m).json`
2. **Trend Analysis**: Compare week-over-week savings to identify optimization opportunities
3. **Command Profiling**: Use `--history` to see which commands save the most
4. **Backup Before Cleanup**: Always backup before manual database operations
5. **CI Integration**: Track savings across team in shared dashboards

## See Also

- [README.md](../../README.md) - Full rtk documentation
- [Token Savings Analytics](../guide/analytics/gain.md) - The full `rtk gain` surface
- [How RTK Savings Work](../guide/resources/savings-explained.md) - What the numbers measure
