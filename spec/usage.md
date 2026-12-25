# Usage per key

`GET /usage` answers what the work of a SecretReaderKey has used: how many jobs
it started and how long runners held them.

Source: `rust/crates/server/src/usage.rs`; the counting is in `runner.rs`
(`claim`, `count_run_time`).

## Who can read it

The caller names the keys in `X-Caos-Secret-Readers`, as on any request, and is
answered about those keys and no others. Holding a key is the whole authority:
there is no list of all keys, and a digest is not enough to ask with. The route
is separate from `/metrics` because that page never names anything.

- No key, or something that is not a key, is a `400`.
- A key that has done no work is answered with zeros. The answer does not say
  whether the key holds secrets.
- A key on the operator's blacklist is still answered: a block stops work, not
  reading what was used.
- A `caos-iroh serve --runner-only` ticket reaches this route, for reading only.
  Its holder still has to present a key to learn what that key used.

## The answer

```json
{
  "since": 1798182000,
  "keys": [
    {
      "key": "<sha256 of the key>",
      "jobs_started": 12,
      "runner_seconds": 340.5,
      "jobs_running": 1,
      "jobs_waiting": 0
    }
  ]
}
```

There is one entry per key, in the order the header names them; a key named
twice has one. `key` is the digest the blacklist uses (`prod/README.md`,
"Blocking a worker or a reader key").

| field | meaning |
|---|---|
| `jobs_started` | jobs a runner has taken. A job that is handed back and taken again counts once |
| `runner_seconds` | how long runners held them, however each hold ended, with the time so far of the ones still running |
| `jobs_running`, `jobs_waiting` | the unfinished ones, at this moment |
| `since` | unix time at which counting began |

- `jobs_started` and `runner_seconds` are totals since the server process
  started, as the counters in `/metrics` are. To add them up over a longer time,
  read them regularly and start again from zero when `since` changes. What was
  used between the last read and a restart is lost.
- The mark follows the request: the jobs a run starts count for the keys that
  the run was started with.
- A request that names several keys counts in full for each of them, so the
  entries of different keys do not add up to the total.
- A request answered from the cache, or that joins an identical run in flight,
  starts no job. The job belongs to the request that started the run.
- Runner time is time in a slot, not CPU time. A resident worker's slot between
  jobs counts for nobody.
