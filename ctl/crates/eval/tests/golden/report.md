# Matched corpus evaluation: tiny-fixture

- manifest schema: 1
- runs per arm per task: 5
- tasks: 2
  - task-a at 1111111111111111111111111111111111111111
  - task-b at 2222222222222222222222222222222222222222

Distributions use the known values only. Unknown means not measured and is never counted as zero.

## Arm baseline

- model: model-x
- budget: 200000 tokens, 5.000000 USD
- hardware: box-1
- runs recorded: 10 of 10
- outcomes: merged 7, failed 1, parked 2

| metric | known | unknown | min | median | p90 | max |
|---|---|---|---|---|---|---|
| coordination calls | 10 | 0 | 7 | 23 | 40 | 41 |
| tokens | 10 | 0 | 23175 | 59741 | 87313 | 98932 |
| duplicate work (attempts) | 10 | 0 | 0 | 0 | 1 | 1 |
| spin (secs) | 10 | 0 | 0 | 0 | 65 | 166 |
| time to merge (secs) | 7 | 3 | 124 | 300 | 578 | 578 |

- cost: 1.800915 USD over 10 runs with a reported cost, 0 runs unknown
- correct: 6 of 6 verified, 4 unknown
- parked causes: spin 1, vendor-exhausted 1 (0 runs unknown)

### Failures

- task-a run 4: parked
- task-a run 5: failed
- task-b run 1: parked

## Arm forgectl

- model: model-x
- budget: 200000 tokens, 5.000000 USD
- hardware: box-1
- runs recorded: 10 of 10
- outcomes: merged 8, failed 1, parked 1

| metric | known | unknown | min | median | p90 | max |
|---|---|---|---|---|---|---|
| coordination calls | 10 | 0 | 7 | 16 | 31 | 41 |
| tokens | 9 | 1 | 16012 | 60827 | 88399 | 88399 |
| duplicate work (attempts) | 10 | 0 | 0 | 0 | 2 | 2 |
| spin (secs) | 10 | 0 | 0 | 0 | 103 | 214 |
| time to merge (secs) | 8 | 2 | 168 | 344 | 594 | 594 |

- cost: 1.600851 USD over 9 runs with a reported cost, 1 runs unknown
- correct: 6 of 7 verified, 3 unknown
- parked causes: busy 1 (0 runs unknown)

### Failures

- task-b run 2: parked
- task-b run 3: failed
