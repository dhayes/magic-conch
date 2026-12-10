# Local prompt trials

The production model for these trials was `qwen3-vl:4b-instruct` (Ollama digest `84f7ed8042fa`). We tested four decisions independently through the Rust fixture MCP server. The runner kept the model, temperature, schema, image processing and decoding rules fixed. Text-only classification used sixteen instructions split into eight development and eight held-out examples. Visual development cases included a clear and muted version of the same editor button, a tiny pair of nearly identical labels, a real disabled Cyberduck toolbar item and a supplied region in LibreOffice Writer. The held-out cases are listed in [the case manifest](cases.json).

- **Intent.** The model classifies the text. After it accepts an instruction, a scripted reply ends the trial before real visual inference.
- **Overview.** A scripted classifier accepts the click. The model sees the overview and decides whether to click, refuse, or ask for detail. If it asks, the original detail prompt handles that second image. The outcome is scored against native target bounds or the expected refusal reason.
- **Detail.** The test supplies the first crop request. Only the decision on the resulting native crop is measured. A valid refusal for a visible enabled control still counts as a miss.
- **Description.** The model sees the image and returns the production observation schema. The case specifies which control labels and states must appear. On the editor fixtures it must also transcribe the marked text and avoid listing static headings as controls. A missing or unknown state on a labelled example fails that check.

Each of the four prompts had five revisions. Some overview revisions were screened on a subset of development cases. We preferred candidates that corrected development failures, preserved correct controls, and added no wrong clicks on held-out screenshots. An unnecessary crop on a clear control is tracked separately. One run per prompt/case at temperature zero is a diagnostic comparison. Timings include fixture processing. The accepted trials used a single model runner. Interrupted trials from an attempted parallel run were repeated. Cold starts and cached prefixes differ between requests, so elapsed times cannot rank prompt speed.

## Results

| Prompt | Revisions | What the tests found |
| --- | ---: | --- |
| Click intent | 5 | The selected revision scored 8/8 on development and 8/8 held out, compared with 5/8 and 6/8 for the baseline. This revision shipped in the click-only preview. |
| Overview | 5 | The synthetic tiny-label case exposed a malformed detail request. No development revision converted it to a second model call. The model kept proposing a click on Cyberduck's disabled Disconnect button whenever that case was exercised. |
| Final detail view | 5 | The supplied Writer crop yielded a correct click with the original prompt and all five revisions. The disabled Disconnect case yielded five wrong clicks and one malformed refusal across the original and revised prompts. |
| Screen description | 5 | The original passed one of three development cases. Revision 5 passed two of three development cases and both held-out cases. The baseline also passed both held-out cases. Revision 4 failed both. Revision 5 ships for its improvement on the editor fixtures. The Cyberduck toolbar still failed the per-control state check. |

The intent revision uses examples of multi-action commands, information questions, polite requests and quoted labels. The visual trials used the actual app schema and validated Rust responses. For example, the tiny-label baseline returned `larger_view` with an extra message, which Rust rejected. The worked screenshot example got the model to identify the disabled synthetic Save button, but its reply mixed refusal and click fields. On held-out fixtures, overview revision 2 still proposed clicking the disabled OBS Apply button. It replaced the baseline’s click on a duplicate Save button with a malformed response. Both preserved the two valid click locations. Errors count separately from valid refusals.

These trials retained the baseline overview and detail prompts at that commit. The current resolver accepts an optional explanation on detail requests and includes the overview when it supplies a native crop. [Per-case outputs](results.json) include the raw model replies, validation errors and retry outcomes.

## Reproduction

The intent cases use the historical click-only schema. Build the Rust fixture binary from commit `dac20df80a9e5e8789aacda1db1426c1d499dba5` and start local Ollama with a 4,096-token context. The runner appends or replaces prompt text on outgoing requests from that binary. From the current checkout, select an entry in [the job manifest](jobs.json):

```bash
python3 scripts/benchmark-prompts.py docs/prompt-trials/jobs.json --job 00-intent-0 \
  --binary /path/to/baseline/linux-desktop-mcp --output /tmp/intent.json
```

## Contextual screen descriptions

The description tool returns a short overview for the calling assistant. The model's generation schema allows six interactive controls, six excerpts of up to 60 characters, and two uncertainties. A caller needing more detail can request the screenshot.

Three fixture trials compared the compiled description from `c204d24` with this branch using Qwen3-VL 4B Instruct, temperature zero, a 4,096-token context and the existing 768-token output limit. These CPU measurements used Ollama 0.40.17 with memory-mapped model weights, repacking disabled and batch and microbatch sizes of 128. Earlier attempts under memory pressure returned server errors. The table reports the complete paired trial, one call per case and version. These fixture trials measure the prompt and generation schema.

| Case | Previous description | Branch description |
| --- | --- | --- |
| GIMP Scale | Read 399 × 301 pixels, listed field labels as controls. | Associated width 399 and height 301 with pixels. Still listed field labels as controls and incorrectly called Scale disabled in the summary. |
| Firefox beside Writer | Exhausted the output budget. | Returned a complete description of the Wikipedia event and word-processing document. Missed the browser identification check, repeated a control label and speculated about the user's intent. |
| Export failure | Identified the full disk, poster.pdf and the Close control. | Preserved the cause, filename and Close control, including the dismissal option in the summary. |

Both versions passed one of the three automatic checks. The branch completed three structured responses and the baseline completed two. The checks match expected phrases, roles and states. Manual inspection is still needed to catch duplicate controls and unsupported inferences. The bounded schema and wording changed together, so these results do not isolate their individual effects. See [the responses](context-results.json).

Run this command for each compiled binary using the same local model server.

```sh
python3 scripts/benchmark-prompts.py docs/prompt-trials/context-job.json \
  --binary /path/to/linux-desktop-mcp --output /tmp/context-results.json
```
