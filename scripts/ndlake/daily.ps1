# ndlake-builder's daily job: the lake pipeline's own daily build (scripts.run_daily, as the PC ran it), a receipt and
# the log in s3://ndlake-094828274452/_builder/, then the box shuts down. Runs as ndu at logon, in ndu's desktop,
# where Norgate's updater runs.
#   - Sunday (UTC): --force, so the weekly dimension of the day (classification) runs although no market traded.
#   - C:\ndlake-builder\next-args.txt: extra arguments for this run only (removed once read).
#   - A run rejected by adjustment_reconciles alone (Norgate restated an old bar of one of the gate's ten names):
#     refresh_gate_tickers.py re-reads those ten names' whole history, then run_daily --force --skip-ndu runs again.
#     Targeted on purpose: a whole-universe re-read needs more memory than the daily box has.
#   - C:\ndlake-builder\force-refresh: this run does that re-read whatever the first build's result (removed once
#     read): the way to rehearse it, or to take a correction of those names in by hand.
#   - C:\ndlake-builder\keep-on: the box stays up after the run (setup, a session at the desktop).
$ErrorActionPreference = 'Continue'
$work = 'C:\ndlake-builder'; $py = 'C:\NDExport\.venv\Scripts\python.exe'; $bucket = 's3://ndlake-094828274452/_builder'
$aws = 'C:\Program Files\Amazon\AWSCLIV2\aws.exe'
$now = (Get-Date).ToUniversalTime(); $stamp = $now.ToString('yyyyMMddTHHmmZ')
New-Item -ItemType Directory -Force -Path "$work\logs" | Out-Null
$log = "$work\logs\daily-$stamp.log"
function Say($m) { Add-Content -Path $log -Value ("[{0}] {1}" -f (Get-Date).ToUniversalTime().ToString('HH:mm:ss'), $m) }
function LastReceipt { $l = Get-Content 'C:\NDLake\_meta\run_receipts.jsonl' -Tail 1 -ErrorAction SilentlyContinue; if ($l) { $l | ConvertFrom-Json } }
function RunDaily([string[]]$extra) {
  $a = @('-m', 'scripts.run_daily') + $extra
  Say ("run_daily " + ($extra -join ' '))
  Set-Location 'C:\NDExport\pipeline'; $env:PYTHONIOENCODING = 'utf-8'
  & $py @a *>> $log
  $rc = $LASTEXITCODE; Say "run_daily rc=$rc"; return $rc
}

Say "== ndlake-builder daily, booted $((Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('u'))"
$extra = @()
if ($now.DayOfWeek -eq 'Sunday') { $extra += '--force' }
if (Test-Path "$work\next-args.txt") { $extra += ((Get-Content "$work\next-args.txt" -Raw).Trim() -split '\s+'); Remove-Item "$work\next-args.txt" }
$runs = @()
$rc = RunDaily $extra
$r = LastReceipt; $runs += @{ args = ($extra -join ' '); rc = $rc; receipt = $r }
$forced = Test-Path "$work\force-refresh"; if ($forced) { Remove-Item "$work\force-refresh" }
if ($forced -or ($r -and $r.status -eq 'rejected' -and (@($r.failed_gates) -join ',') -eq 'adjustment_reconciles')) {
  Say $(if ($forced) { "force-refresh: the gate's ten names re-read whole, then the daily build again" } else { "rejected by adjustment_reconciles alone: the gate's ten names re-read whole, then the daily build again" })
  Set-Location 'C:\NDExport\pipeline'; $env:PYTHONIOENCODING = 'utf-8'
  & $py "$work\refresh_gate_tickers.py" *>> $log
  $rcr = $LASTEXITCODE; Say "refresh_gate_tickers rc=$rcr"
  $rc = RunDaily @('--force', '--skip-ndu')
  $r = LastReceipt; $runs += @{ args = 'refresh_gate_tickers + --force --skip-ndu'; refresh_rc = $rcr; rc = $rc; receipt = $r }
}
$out = @{ at = $now.ToString('o'); finished = (Get-Date).ToUniversalTime().ToString('o'); status = $(if ($r) { $r.status } else { 'no receipt' }); watermark = $(if ($r) { $r.watermark } else { $null }); runs = $runs }
$out | ConvertTo-Json -Depth 8 | Set-Content -Path "$work\receipt.json" -Encoding utf8
& $aws s3 cp "$work\receipt.json" "$bucket/receipts/$stamp.json" --only-show-errors
& $aws s3 cp "$work\receipt.json" "$bucket/receipts/latest.json" --only-show-errors
& $aws s3 cp $log "$bucket/logs/daily-$stamp.log" --only-show-errors
if (Test-Path "$work\keep-on") { Say "keep-on: the box stays up" } else { Say "shutting down"; shutdown /s /t 120 /c "ndlake-builder: daily run done" /d p:0:0 }
