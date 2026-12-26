## User outcome

What can someone do after this change? Link the release issue and explain any change to stored settings, commands or output.

## Interface checks

Describe the result and the check you ran for each affected interface. For an interface-specific change, explain which behavior stays local and which outcomes the others still need.

| Interface | User path and evidence |
| --- | --- |
| Desktop GUI | |
| Interactive TUI | |
| Scriptable CLI | |

For shared changes, verify that settings, units, errors and missing data agree across clients. For host actions, verify which machine changed and that unrelated machines stayed untouched. Check denied access and disconnects. List any platform or workflow still untested.

For live views, record how you checked [visual stability](../docs/DESIGN.md#visual-stability) through updates and recovery. Include control positions, complete readings, selection and focus. For session or incident features, identify the attribution source, coverage gaps and any data that leaves the machine.

## Verification

Include the result of `./scripts/check` and any relevant package, hardware or migration checks. For platform changes, identify the OS, architecture and VM or physical machine. For rendering changes, record the adapter and driver if known.
