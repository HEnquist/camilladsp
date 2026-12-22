# Contributing

Contributions are welcome.
This project has a single maintainer,
who reviews every change and keeps the merged code working for years afterwards.
The guidelines below keep that manageable.
They are not strict rules, since every issue and pull request is different, so use your judgement.

Two things are firm.
A larger pull request that was not discussed in an issue first is closed,
see [Larger changes start with an issue](#larger-changes-start-with-an-issue).
A pull request that is mostly bloat is not accepted,
see [No bloated pull requests](#no-bloated-pull-requests).
Smaller problems, such as some duplicated code, are normal and get fixed in review.

The README and `AGENTS.md` add the details for this repository,
such as which branch to target and how to run the tests.

## Larger changes start with an issue

Bug fixes, doc corrections and other small changes can go straight to a pull request.
For a new feature, an API change, a rework, or anything else beyond a small fix,
open an issue first.
Describe the problem and the approach you have in mind.
Wait for a reply from the maintainer before writing the code.
A larger pull request without that discussion is __closed__, even when the code works.
Opening the issue and the pull request right after each other does not count,
since the approach never got discussed.
If you are unsure whether a change is small, open an issue.

Every merged change has to be maintained, tested and documented for as long as the project lives,
and that work falls on the maintainer, not the contributor.
If that cost is large compared to the benefit, the change may not be merged, even when it is correct.
Often the same idea fits in a much smaller change within the existing design,
and the issue is where that gets worked out.

## No bloated pull requests

AI-assisted contributions are fine, bloated ones are not.
A pull request that is mostly bloat, much larger than the change needs, is __not__ accepted,
whoever or whatever wrote it.
Some duplicated code or a few lines too many gets pointed out in review,
and the pull request can be merged once it is updated.

Every changed line has to earn its place.
Before submitting, go through the diff and ask for each change:

- Why is this line here?
- Does it belong in this pull request?
- Could it be smaller, or reuse code that is already there?

The most common kinds of bloat are duplicated code and reformatting of untouched lines.
If an agent wrote the code, put these questions to the agent,
and repeat until cutting more would remove something of real value.
`AGENTS.md` has these points in short form.
Many coding agents read it on their own, otherwise point yours to it.

### Docs and comments

Doc comments and code comments are part of the diff too.
Match the length and style of the docs around them.

- Say what the item does and what a caller needs to know to use it.
  Skip what is already clear from the name and the signature.
- Do not restate the documentation of the operating system, a device API or a library.
  Link to it, and describe only what is specific here.
- Leave out caveats for things that do not happen in practice.
  One sentence about a real limitation is worth more than a list of unlikely ones.
- A code comment explains why, not what the next line does.
- Do not reword existing docs unless they are wrong.

## Keep issues and pull requests short

Say what the problem or the change is.
For a bug, give a minimal way to reproduce it.
For a performance change, give the key numbers.
A multi-page write-up is not needed.

Add background only where it changes what the fix should be,
such as the sample rates, channel counts or platform involved.
One sentence on how much it matters to you helps to judge urgency
("blocks our release", "nice to have").
Leave out the story of the project you use it in, or of the study the finding came from.

Findings from a tool or an agent are welcome too.
Check them yourself before opening the issue,
and cut the report down to the same essentials, plus a suggested fix if you have one.

Only make claims that can be checked from the issue or pull request itself.
A reference to a private repository, or to results nobody else can see, cannot be checked.
