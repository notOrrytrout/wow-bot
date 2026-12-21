# Explain facing and scheduler waits without changing decisions

## Why

The c6c8f65 run showed seven fallback outcomes but did not distinguish
missing observations from nonmatching orientation. The map-backed replay
also reproduced six safe rejections at a local floor ambiguity.

## Scope

Expose bounded lifecycle and deadline evidence through existing diagnostics
and the operator CLI. Keep authoritative observation requirements, movement,
collision, and deadlines unchanged. Run the two route fixtures offline.
