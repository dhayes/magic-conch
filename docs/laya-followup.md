# Laya control selection and abstention

The first evaluation already offered an explicit abstention answer on every GUI case. Only enabled control IDs were eligible for selection. Choosing an enabled sibling when the desired control is disabled is still an error. The follow-up asks whether changing the decision format, checkpoint or evidence can help.

## What other practitioners tried

- Reddit participants pointed to the model card's drop on large choice sets and debated how well an untuned checkpoint transfers to unfamiliar tasks. On Hacker News, practitioners proposed comparing fine-tuned Laya with Jev on the same task and test set, including calibration and latency. We applied the matched-test principle to the two locally available Laya checkpoints. This experiment supplies no head-to-head Jev result. [Reddit discussion](https://www.reddit.com/r/LocalLLaMA/comments/1wm0cn0/convaiinnovationslaya_multilingual/) · [Hacker News discussion](https://news.ycombinator.com/item?id=49890235)
- The [browser checkpoint discussion](https://huggingface.co/cklxx/laya-browser/discussions/1) documents a reproduced failure: adding an irrelevant dropdown caused the browser model to choose SELECT even when the request said “click.” The proposed mitigation is to constrain available operations to those justified by the task, with contrastive examples for training. Merely changing the verb did not consistently fix it.
- The [Laya browser fine-tuning guide](https://github.com/NandhaKishorM/laya/blob/main/docs/finetune_browser_agent.md) reports that placing element descriptions in the choices reduced truncation and improved live completions from 6/16 to 10/16 on their suite. It also documents spurious DONE predictions learned from simplistic completion examples. Completion of a task and absence of an eligible control are different decisions.
- An [independent Jev/Laya comparison](https://anth.us/articles/jev-vs-laya/) reported better results after fine-tuning with domain-specific feedback. It evaluated text judgements. Testing transfer to native controls requires different labels, negatives and outcome checks.

## Test design

An independent reviewer froze sixteen synthetic tasks before seeing the new predictions. Eight paired screens each have an answerable instruction and one requiring abstention. The cases include a missing target, a wrong group, an already-disabled control and genuine ambiguity. The answer keys stay outside model inputs. Reversing the candidates is a paired perturbation, so there are sixteen distinct task prompts across eight layouts. Always abstaining scores 8/16. Record correct actual selections, unnecessary refusals and wrong selections alongside total correct.

The base-model experiment compares ordinary choice plus explicit abstention with first asking whether enough evidence exists, and with checking each candidate independently. Neither the models nor the benchmark harness send input to a desktop.

## What happened to the absence option

The model already saw an explicit abstention choice in the original run. We held the real controls and their order fixed, moved abstention to the first or last slot, and compared the original wording with a longer description covering missing, disabled and indistinguishable controls.

A separate replay checked the final input tensors for all 64 wording/position conditions. The entire absence text and each real choice were present at active option markers. Moving the original wording changed thirteen of sixteen outputs; the original-last setting got three refusals right and the more explicit wording got two at either position. [All four results and encoding verification](laya-abstention.md)

## What the choices changed

The generic INT8 model picked two of eight real targets and made eight wrong concrete proposals in the original order. Putting a separate binary evidence check in front reduced wrong proposals to three but lost both correct picks. Testing each candidate independently found one correct target and produced eight wrong proposals.

The browser-trained checkpoint picked six real targets in the original order and three after reversal. On both runs it suggested an action on all eight tasks requiring abstention. For example, with the music channel's Mute control disabled, it proposed muting Narration. On the ambiguous request to pause a backup, switching only the offered option order switched the selected backup. These are consequential errors even when the operation itself is a valid click.

An exploratory replay tested whether independent agreement could rescue a practical subset. Requiring the generic model and lexical matcher to pick the same node suppressed every proposal. Requiring agreement between the browser checkpoint and the lexical matcher yielded three correct and four wrong proposals; also requiring stability across the two orders left two correct and four wrong. The lexical matcher by itself had three correct and five wrong. The replay judges ID agreement only; it cannot confirm the intended operation or its effect.

Keep the desktop on its existing accessible-reference path. The most useful next Laya test would give a ranker **only** candidates already inside the requested group with verified state, pair each positive with a close disabled or wrong-group negative, and judge completion from the application state. Reserve new applications for evaluation before tuning. A model that declines more often must still help on answerable tasks.

[Browser checkpoint, dependencies and raw results](laya-browser-evaluation.md) · [Generalist results](laya-abstention.md)

Reproduce the agreement check without downloading either model:

```sh
python3 scripts/score-laya-agreement.py docs/laya-abstention-heldout.ndjson --specialist docs/laya-browser-held-out.ndjson
```
