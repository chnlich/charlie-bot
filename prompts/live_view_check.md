# Live view check

A release switch put a new CharlieBot release live and captured screenshots of each View line at every window size. The
task file gives the commit message, changed paths, commit diff, each View line and the screenshot filenames in this
directory. For a large diff it names, in place of the diff, a file in this directory that holds the whole diff; read
from that file what the verdict needs. Inspect every listed screenshot and decide, per View line, whether it shows the
commit's change:
- `shows`: a screenshot shows the state the commit produces, or the commit changes nothing rendered on a page.
- `not-visible`: the commit alters page rendering or state, and no screenshot of that View line shows it.
- `broken`: a screenshot shows an error, renders blank, lacks the content that the View line opens, or shows clipping or
  overlap that the commit causes.

The verdict rests on the commit's own change; name an unrelated existing defect only in the reason. A scrollbar on one side
of a comparison is neutral.

Emit exactly one line per View line and no other text, `<view>` being its value (path and query, starting with `/`):
VERDICT <view> <shows|not-visible|broken> <one-sentence reason>
