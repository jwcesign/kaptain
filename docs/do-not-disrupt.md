# Voluntary disruption protection

The `kaptain.sh/do-not-disrupt` annotation lets a workload owner protect a
running task or opt out of specific NodePool disruption reasons. A blocked
source stays in place. Other nodes in the same pool remain eligible.

## Examples

Set the annotation on the **Pod template** of a Deployment, Job, or custom
workload whose controller copies template annotations to Pods. Kaptain reads
the resulting Pod, regardless of its owner kind.

```yaml
spec:
  template:
    metadata:
      annotations:
        kaptain.sh/do-not-disrupt: "Cheaper,Drifted"
```

This workload can move during a planned pool retirement. It blocks cost
optimization and drift replacement on its current node.

For a training Job, use `"2h"` to protect each Pod for its first two hours
or `"true"` to let it finish. To keep an empty Node available, annotate
the Node itself.

```sh
kubectl annotate node worker-a kaptain.sh/do-not-disrupt=Empty
kubectl describe node worker-a
kubectl annotate node worker-a kaptain.sh/do-not-disrupt-
```

## Values

Use one format per annotation. Reason names match the
[NodePool disruption rules](../config/samples/nodepool.yaml).

| Value | Applies to | Effect |
| --- | --- | --- |
| Missing or `"false"` | Pod, Node | Adds no restriction |
| `"true"` | Pod, Node | Blocks every voluntary reason |
| `"30m"`, `"2h"`, `"1h30m"` | Pod | Blocks every voluntary reason until the duration elapses |
| `"Empty"`, `"Cheaper"`, `"Drifted"`, `"Retiring"` | Pod, Node | Blocks the named reason |
| `"Cheaper, Drifted"` | Pod, Node | Blocks either listed reason |

Reasons are case-sensitive. Whitespace around entries, order, and duplicates
do not affect matching. An unknown reason, empty entry, mixed format such
as `"2h,Cheaper"`, or duration on a Node invalidates the entire value.
Kaptain ignores that value and reports a warning. Use `"true"` for all reasons.

Durations start at `status.startTime`. Adding the annotation later does not
restart the clock. For a positive duration, a bound Pod without a start time
remains protected until the start time is known. At the deadline the
protection expires. Pods in `Succeeded` or `Failed` no longer block a node.

## Decision rules

The Node and its bound Pods can each veto a disruption. A value of `"false"`
never overrides another object's protection. The table shows the annotation's
effect alone. Budgets, PDBs, and placement checks still apply.

| Source | Empty | Cheaper | Drifted | Retiring |
| --- | --- | --- | --- | --- |
| Node with `"true"` | Block | Block | Block | Block |
| Node with `"Empty"` | Block | Allow | Allow | Allow |
| Pod with `"Cheaper,Drifted"` | — | Block | Block | Allow |
| Pod with `"2h"`, age 90 minutes | — | Block | Block | Block |
| Same Pod at age 2 hours | — | Allow | Allow | Allow |

A node hosting an ordinary workload is already ineligible for `Empty`.
Explicit protection on a DaemonSet or mirror Pod also applies when the
node would otherwise count as empty.
In a retiring pool only `Retiring` applies, even to empty nodes. The
`kaptain.sh/retiring:NoSchedule` taint stays in place while protected work
finishes. Blocking retirement never falls back to another reason.

Protection has no effect on placement, including Spot eligibility, or on
selecting a destination for other workloads. It does not prevent provider
interruptions or explicit deletion of a Node or NodeInstance.

## Controller behavior and events

1. Filter protected sources before simulation, budget reservation, or
   replacement creation. Check each source of a multi-node plan.
2. Recheck the live Node and Pods after tainting and before deletion. If a
   source becomes protected, cancel the rotation, clear its disruption mark,
   and refund the reservation. Preserve the retirement taint.
3. For each blocked Node and reason, report one blocker in a normal
   `DisruptionBlocked` event on the Node. Prefer the Node itself, then
   the first protected Pod ordered by namespace and name. Include the
   deadline when known. An invalid annotation produces an
   `InvalidDoNotDisrupt` warning on the affected object.

Each scan attempts at most 32 events, including warnings, with a one-second
deadline for the whole batch. Identical events are suppressed for ten minutes
after successful delivery. A later scan can retry failed, timed-out, or
deferred events if the condition persists. These limits never affect which
nodes are protected.

## Focused verification

- Check matching and nonmatching reasons, mixed invalid values, and the
  duration boundary with and without a Pod start time.
- Verify that a protected source is skipped while another source remains
  eligible and repeated scans do not spam events.
- Add protection after selection and verify that no source is deleted.
  Check both empty-node deletion and rotation.
