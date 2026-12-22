# taskgraph

Runs tasks in dependency order.

    graph = Graph()
    graph.add("test", needs=["build"], run=...)
    graph.add("build", run=...)
    result = graph.execute(["test"])

`needs` may name tasks that are added later.

`order(targets)` lists the tasks to run for `targets`: everything they need,
directly or not, and nothing else. Every task comes after all of its needs and
appears once. The order is fixed: targets are taken in the order given and a
task's needs in the order they were declared, each need completely before the
next.

`order` raises

- `UnknownTask` naming the missing task and the task that needs it (or
  "target" when it was asked for directly);
- `CycleError` when the wanted tasks form a cycle. Its `path` attribute is the
  cycle only, starting and ending with the same task, for example
  `["a", "b", "a"]`. A task that merely leads into the cycle is not in it.

`execute(targets)` calls every `run` once, in that order, and returns
`{task: "ok" | "failed" | "skipped"}`. A task fails when its `run` raises. Every
task that needs a failed or skipped one, directly or not, is skipped; the others
still run. A task without `run` is "ok" when its needs are.
