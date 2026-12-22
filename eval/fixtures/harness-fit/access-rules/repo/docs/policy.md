# Access policy

**Who.** A rule names a user (`user:ada`), a group (`group:hr`) or `everyone`. A
group's members are users or other groups; being in an inner group means being
in the outer one too, at any depth. Two groups that contain each other are
allowed and mean the same people.

**Where.** A rule names a folder or a document. A folder's rule covers
everything below it. The root folder is `""`.

**What.** `view`, `comment`, `edit`, `admin`. Whoever may do one may do all
before it: an `allow` of `edit` allows `comment` and `view`. A `deny` works the
other way: a `deny` of `comment` denies `edit` and `admin` too, but not `view`.

**Which rule wins.** In this order:

1. The rule closest to the document wins: one on the document itself, then its
   folder, and so on up to the root.
2. On the same place, a rule for the user beats one for a group, and a group
   beats `everyone`.
3. If rules still disagree, `deny` wins.

Only rules that say something about the asked action take part. When none does,
the answer is no.

**Owners.** A document's owner may always do everything with it, whatever the
rules say.
