# Repair the second runtime audit findings

## Why

The audit of ec0aa15 reproduced two quest stalls and premature service startup
success. Source review also identified stale session evidence, missing
inventory authority, relay contention, and recovery logic that could not resume.

## What changes

Use the existing observation, movement and mission paths to repair stuck
workflows. Keep automatic buying and selling fail-closed. Verify the local
worker and listener readiness before reporting successful managed startup.
Measure object projection separately without changing frame processing.
