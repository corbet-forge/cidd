# The scheduled trigger fires every 15 minutes (2, 17, 32 and 47 past the hour; the slot at :17 is the old hourly one). Only ONE run per hour is the full
# reconciliation (fleet-build: cache audit and repair, republication; fleet-render: the backstop for a missed webhook); the other three are freshness runs: fleet-build
# builds only when the last successful full build lags behind main's build inputs (fleet_build_is_current, fleet-source-current.sh), fleet-render does nothing.
#
# The slot comes from the creation time of the pipeline (CI_PIPELINE_CREATED, epoch seconds, so a queue delay of up to 13 minutes still lands in the same slot):
# the quarter that holds minute 17 is the full one.
fleet_cron_slot_is_full() {
  fleet_cron_created=${CI_PIPELINE_CREATED:-}
  case "$fleet_cron_created" in
    ''|*[!0-9]*) fleet_cron_created=$(date -u +%s) ;;
  esac
  fleet_cron_minute=$(( fleet_cron_created / 60 % 60 ))
  [ "$fleet_cron_minute" -ge 15 ] && [ "$fleet_cron_minute" -lt 30 ]
}
