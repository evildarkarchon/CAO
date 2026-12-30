# Cathedral Assets Optimizer

Cathedral Assets Optimizer recognizes files in Bethesda game mods and decides how each should participate in an optimization run.

## Language

**Asset**:
A file recognized as a candidate for optimization or archive handling during an optimization run.
_Avoid_: Resource, input file

**Asset Kind**:
An Asset's broad behavioral category: Texture, Mesh, Animation, or Archive.
_Avoid_: File type, extension

**Asset Variant**:
A distinction within an Asset Kind that changes how the Asset is handled, such as a standard or terrain Mesh and a native or convertible Texture. Enabled conversion is sufficient work to route a convertible Texture.
_Avoid_: Subtype, extension

**Loose Asset**:
An Asset stored directly in a mod's directory tree. When it shares a game path with an Archived Asset, the Loose Asset takes precedence in Bethesda games.
_Avoid_: Unpacked Asset, standalone file

**Archived Asset**:
An Asset stored inside an Archive. It is shadowed by a Loose Asset with the same game path.
_Avoid_: Packed file, archive entry

**Profile**:
A named set of one game's rules and the user's preferences for optimizing it: its Profile Capabilities, its Archive Rules, its Texture Target and Mesh Target, its Conversion Preference, and its Packing Exclusions, ignored-mods list and custom Headpart Meshes. Cathedral Assets Optimizer ships base Profiles and lets the user create and edit others.
_Avoid_: Game mode, profile settings, preset

**Profile Capability**:
An Asset Kind or optimization behavior supported by the selected game profile. A Run Request that contradicts a Profile Capability ends its run in a Policy Conflict.
_Avoid_: Feature flag, UI availability

**Texture Target**:
The format a Profile compresses Textures to, and the formats it converts Textures away from.
_Avoid_: Texture profile, output format

**Mesh Target**:
The NIF file, user and stream version a Profile writes Meshes as.
_Avoid_: NIF version, mesh format

**Archive Rules**:
The rules a Profile's Archives are written by: its game's containers, naming and extension, whether that game keeps Textures in their own Archive, and the Profile's Archive Limit.
_Avoid_: Archive naming rules, BSA settings, archive settings

**Archive Limit**:
The most source bytes one Archive a Profile creates groups together: the Profile's maximum Archive size, or its game's default when it gives none, never past the game's Archive Size Cap. It only groups files: an Asset larger than it gets an Archive of its own.
_Avoid_: Max BSA size, Archive Size Cap

**Archive Size Cap**:
The most bytes one written Archive of a game may ever take, whatever its Profile asks. Skyrim BSAs have one; Fallout 4 BA2s do not. It is the only Archive size that can fail an Asset.
_Avoid_: Archive Limit, hard limit

**Selected Profile**:
One Optimization Run's read of its Profile, taken once during Preparing: its Profile Capabilities, Conversion Preference, Archive Rules, Texture Target and Mesh Target, Packing Exclusions, ignored-mods list, and custom Headpart Meshes. Every part of the run uses this one read.
_Avoid_: Profile snapshot, profile settings

**Conversion Preference**:
The Selected Profile's choice of whether requested Texture work also converts convertible Textures. It is not a Profile Capability: its absence never contradicts a Run Request. A Run Request never carries it; requested Texture work picks it up during Preparing.
_Avoid_: TGA option, convert flag

**Dry Run**:
A non-mutating optimization run that evaluates eligible Loose Assets and plans the Archive work an Apply run would do, without extracting, creating or deleting Archives. Its Run Request requests the work the user chose, Archive work included.
_Avoid_: Preview mode, simulation

**Optimization Run**:
One attempt to evaluate or mutate selected mod Assets under a single immutable Routing Policy, ending in one Run Outcome.
_Avoid_: Asset Run, process, job

**Run Executor**:
The internal synchronous component that traverses the Run Phase sequence for one Optimization Run and commits its terminal result. It owns no scheduling, dispatches no events, and is the deepest deterministic seam beneath the public Optimization Run.
_Avoid_: Runner, engine, worker

**Run Toolset**:
The Asset backend and Archive seams (Archive reader, Archive writer, and volume probe) one Optimization Run's work goes through, built by Preparing from the same Selected Profile as its Routing Policy. An Optimization Run reaches Processing Assets, Archive discovery's checks, Archive extraction, and Archive Finalization only through it, so one lazy Asset backend serves all Asset processing and one reader and one Capacity Check serve all three Archive stages. A Dry Run evaluates Assets without staging or Quarantine and uses only the Archive read and capacity-check seams — never extraction, Archive writing, or mutation — planning Archive work from the Selected Profile's Archive Rules.
_Avoid_: Run Work Service, adapters

**Optimization Run Service**:
The public component that validates a Run Request, starts one Optimization Run, and hands it back as an owning Run Handle. It owns scheduling and the run services, so the GUI supplies intent rather than orchestrating a run.
_Avoid_: Manager, runner, job queue

**Run Handle**:
The movable, non-copyable owner of one started Optimization Run. It exposes terminal query and waiting, and its active destruction requests cancellation and waits for termination rather than abandoning the run. It offers no pause, resume, restart, mutable configuration, or Run Worker access.
_Avoid_: Future, task, thread handle

**Run Scheduler**:
The injectable seam that starts the single Run Worker of one Optimization Run, keeping scheduling on a plain `std::thread` and outside presentation code. A scheduler that cannot start a Run Worker produces a terminal Failed result rather than a Start Error, because the run already exists.
_Avoid_: Thread pool, task runner, worker pool

**Run Worker**:
The scheduled unit of execution that carries one Optimization Run to its terminal result. It is what a Run Scheduler starts and a Run Handle joins, and it is not the Run Executor, which is the synchronous component the worker invokes to traverse the Run Phase sequence.
_Avoid_: Run Executor, thread, background task

**Run Request**:
The immutable Mod Selection, Archive Precedence, execution mode, profile identity, requested work, and Work Choices used to start one Optimization Run. It carries every choice the user makes for the run that its Admission Rules admit, and no profile fact.
_Avoid_: Options, command arguments

**Admission Rule**:
A rule by which a run's Mod Selection or Profile Capabilities hold back some of the user's choices from its Run Request: a Several Mods selection holds back Mesh levels above Necessary, and an unsupported Profile Capability holds back the work it would need. A held-back choice is kept as the user made it, never erased, and is neither a Policy Conflict nor a Start Error.
_Avoid_: UI rule, gate, forced option

**Work Choices**:
The user's choices for how one Optimization Run does its requested work: how Textures are optimized and resized, how Meshes are optimized, what becomes of an extracted Archive, and how Archive Finalization packs. They never request work or decide routing, and they are not profile facts. Choices for work that is not requested have no effect.
_Avoid_: Options, settings, optimizer settings

**Start Error**:
A structural Run Request conflict or an already-active Optimization Run that prevents a new run from starting. It produces no Run Outcome.
_Avoid_: Failed run, exception

**Run Failure**:
A retained failure of Optimization Run preparation or orchestration, distinct from an Operation Failure attached to a completed Asset or Archive attempt and from a Safety Cleanup failure. A Run Failure is Run Evidence that the Run Executor considers when classifying the Run Outcome.
_Avoid_: Start Error, Operation Failure, Safety Cleanup failure, Run Outcome

**Policy Conflict**:
The Run Failure, found during Preparing, of a Run Request whose Routing Policy cannot be compiled against its Selected Profile: it requests work, or work that requested work derives, that contradicts a Profile Capability, or the Profile's Archive extension is missing, malformed, or the same as a built-in Asset extension. It lists every conflict at once and ends the run Failed. A choice an Admission Rule held back never reaches it, and a Conversion Preference the Profile cannot honour is not one.
_Avoid_: Start Error, capability error, validation error

**Run Outcome**:
The terminal classification of an Optimization Run: Succeeded, Completed With Failures, Cancelled, or Failed. Partial mutation is outcome detail, not a separate outcome.
_Avoid_: Status, partial completion

**Run ID**:
The unique identity of one Optimization Run, carried by its events and terminal result so observations from different runs cannot be confused.
_Avoid_: Thread ID, task ID

**Run Event**:
One immutable ordered publication from an Optimization Run: a Run Phase transition, Run Diagnostic, Run Failure, or terminal result. Run Events are a live observation history and do not include every fact retained as Run Evidence.
_Avoid_: Run Evidence, log message, callback

**Run Phase**:
A stable lifecycle stage of an Optimization Run, from preparation through Safety Cleanup. A Run Phase may report determinate or indeterminate Run Progress.
_Avoid_: Step, task

**Phase Skip Reason**:
A stable category explaining why an Optimization Run reported a Run Phase as inapplicable. It must state something the run knows when it skips, never the outcome of a phase that did not run. The only one is No Requested Work. A Dry Run is not a Phase Skip Reason: it reports its Archive phases as planned, not skipped (see Planned Archive Work). It is distinct from Skip Reason, which excludes one recognized Asset rather than a whole Run Phase.
_Avoid_: Skip Reason, phase status, disabled phase

**Run Progress**:
A phase-local account of completed Asset or Archive attempts and the known total for the current Optimization Run phase. It describes advancement, not success or overall elapsed work.
_Avoid_: Global percentage, work completed

**Run Diagnostic**:
An informational or warning-level observation emitted by an Optimization Run that never determines its Run Outcome.
_Avoid_: Operation Failure, log message

**Run Evidence**:
The owned factual record accumulated by an Optimization Run from Preparing through Safety Cleanup, including successfully established Mod Roots, Routing Policy, and Archive Precedence; the latest account of each traversed Run Phase; Run Diagnostics; Run Failures; Operation Failures; collisions; completed attempts; and cleanup failures. Run Event history is separate: observers may receive multiple progress transitions while Run Evidence retains the terminal account for that Run Phase. Mutation summaries and aggregate counts are derived from authoritative Run Evidence rather than retained as independent facts. Run Evidence becomes immutable after Safety Cleanup and never determines the Run Outcome; the Run Executor classifies the terminal result from the retained facts.
_Avoid_: Run Outcome, event history, log

**Application Log**:
The per-profile record, written for people, of what Cathedral Assets Optimizer did across a session's runs. It is never Run Evidence, and no Run Outcome depends on it.
_Avoid_: Run Evidence, run details

**Safety Cleanup**:
The terminal Run Phase that releases run resources and removes only temporary artifacts owned by the Optimization Run. It neither rolls back completed mutations nor deletes backups or failed-output evidence.
_Avoid_: Rollback, finalization

**Temporary Ownership**:
An Optimization Run's durable claim over temporary paths it creates for Safety Cleanup. It permits cleanup of only those paths and may outlive a committed destination if ownership release fails; it never covers source Assets, backups, or committed outputs.
_Avoid_: Output ownership, blanket Mod Root cleanup

**Committed Mutation**:
A durable filesystem change completed by an Optimization Run. It is retained even when a later operation causes cancellation or failure.
_Avoid_: Temporary artifact, partial write

**Attempt Outcome**:
What one completed Asset, Archive extraction, or Archive Finalization output attempt left behind: its mutation state, its Operation Failure if any, and whether the Optimization Run can safely continue. Partial or unknown mutation is never safe to continue and never a success.
_Avoid_: Operation Failure, attempt result

**Operation Failure**:
Why one Asset or Archive attempt did not complete, as a stable category with its detail. Its mutation state and continuation belong to the attempt's Attempt Outcome, since a failed attempt may still have committed.
_Avoid_: Exception, error log, Attempt Outcome

**Quarantine**:
The Apply-only renaming of a Texture or Mesh whose content cannot be decoded, so that later runs and Archive creation leave it alone. A Texture or Mesh that could not be read at all, because another program holds it, access is denied or decoding ran out of memory, is never quarantined, since nothing says it is corrupt; its attempt is an Operation Failure that is safe to continue. A completed Quarantine is a Committed Mutation, and the Asset's attempt is still an Operation Failure. An Asset that cannot be quarantined makes the run unsafe to continue.
_Avoid_: Delete, backup, skip

**Archive Precedence**:
The explicit high-to-low ordering used when Archives within one Mod Root contain the same game path. The first Archive wins among Archived Assets, while a Loose Asset always takes precedence.
_Avoid_: Filesystem order, discovery order

**Archive Collision**:
The presence of the same canonical game path in more than one Archive within one precedence scope. Archive Precedence selects the winner, and the collision is reported before extraction.
_Avoid_: Duplicate file, overwrite

**Unsafe Game Path**:
An Archived Asset path that is empty or absolute, escapes its root, contains characters Windows forbids, or could alias a Windows device or reserved name. An Unsafe Game Path anywhere in a selected Archive, shadowed or not, is a Run Failure found before extraction.
_Avoid_: Invalid file name, bad entry

**Capacity Check**:
A comparison of an Optimization Run's estimated Archive work against the free space on each affected volume. A shortage found before any Archive is extracted is a Run Failure under Apply. A shortage found later fails only the Archive work it guards and leaves the run safe to continue. A Dry Run, which needs no space and still reports the rest of its plan, runs the check an Apply run makes before extracting Archives and the one it makes before creating Archives, over the same estimates, and a shortage at either is a warning-level Run Diagnostic. A shortage carries its Mod Root, its estimated bytes and the available bytes as data. Unknown free space never fails a Capacity Check. A probe that cannot answer, even by panicking, gives an unknown answer; a Mod Root on an unknown volume is checked against the whole run's estimated Archive work.
_Avoid_: Disk check, free-space validation

**Archive Finalization**:
The Run Phase that, when the Routing Policy requests Archive creation, commits planned output Archives and any required new Loading Plugins, cleans their source sets, and maintains Loading Plugins for existing Archives. It never removes a plugin. With Dummy Plugins off it creates none either, and leaves out any output whose sources would be deleted while no plugin loads it, warning instead. Whether or not Archive creation is requested, an Apply run's Archive Finalization prunes empty directories left within each Mod Root. Under Dry Run it plans its output Archives, and the Dummy Plugins they would need, from the same inputs and stops: it packs, commits and cleans nothing, maintains no Loading Plugin and prunes nothing. A Dry Run's plan is an estimate made from the Mod Roots as they are, since an Apply run plans after Archive extraction and Loose Asset optimization. It does not run after cancellation or fatal failure.
_Avoid_: Safety Cleanup, packing callback

**Planned Archive Work**:
The Archive extraction plans and planned output Archives a Dry Run records instead of attempting them. A Dry Run runs Archive discovery's checks as an Apply run does before it plans, so an unreadable Archive, an Unsafe Game Path or a bad Archive Precedence fails the Dry Run as it would fail the Apply run. A Dry Run reports Extracting Archives and Archive Finalization as planned rather than executed or skipped, and a planned Run Phase carries no Run Progress. Planned Archive Work is kept in Run Evidence as facts separate from attempts; mutation summaries never count it, and it never determines the Run Outcome.
_Avoid_: Skipped Archive work, simulated extraction, zero-attempt phase

**Loading Plugin**:
A game plugin whose presence makes one or more Archives load under the selected game profile's Archive Rules. It may be a full plugin or a Dummy Plugin.
_Avoid_: Archive, Dummy Plugin

**Dummy Plugin**:
A Loading Plugin whose bytes exactly match the selected game profile's canonical dummy content. Matching bytes do not establish which tool created it.
_Avoid_: Same-size plugin, CAO-owned plugin, generated plugin, empty plugin

**Packing Exclusion**:
A profile rule, matched against an Asset's path within its Mod Root, that keeps matching Loose Assets out of Archives the run creates. Those Assets stay loose and are never deleted as packed sources. It is not a Skip Reason: the Asset may still be optimized.
_Avoid_: Ignored file, blacklist

**Mod Root**:
The directory tree of one selected mod, processed independently and defining one Archive Precedence scope. Headpart Mesh identification is the one exception: it spans the whole Mod Selection.
_Avoid_: Input directory, filesystem root

**Mod Selection**:
The request to process either one Mod Root or the child Mod Roots beneath a selected mods directory. It is resolved into an ordered set of Mod Roots, less any Mod Exclusions, during Preparing. A Several Mods selection optimizes Meshes at the Necessary level at most.
_Avoid_: Mode, input path

**Mod Exclusion**:
A child directory beneath a selected mods directory that Several Mods selection skips: a mod-manager separator, or a mod named in the profile's ignored-mods list. Each Mod Exclusion is reported as a Run Diagnostic and never affects the Run Outcome.
_Avoid_: Ignored Mod Root, filtered folder

**Mesh Reference Maintenance**:
Updating a Mesh when a referenced convertible Texture is converted. It is Mesh work even when mesh optimization is otherwise disabled.
_Avoid_: Mesh optimization, path cleanup

**Headpart Mesh**:
A Mesh that needs head-part-specific optimization because a plugin anywhere in the Mod Selection, or the profile's headpart list, names it as a character head part, or because it lies under a facegen path.
_Avoid_: Head mesh, facegen mesh

**Effective Asset Tree**:
The definitive directory tree discovered after enabled Archives are extracted while preserving Loose Asset precedence. Non-Archive Assets are routed from this tree exactly once.
_Avoid_: Merged filesystem, extracted files

**Routing Decision**:
The policy-aware outcome that identifies an Asset and determines whether and where it participates in an optimization run.
_Avoid_: Dispatch result, file filter result

**Routing Ledger**:
The batch routing outcome that groups Routed Assets by Routed Asset Phase and counts recognized exclusions by Skip Reason without retaining unsupported paths, scheduling, or executing work.
_Avoid_: Routing plan, work queue

**Routing Policy**:
The immutable, run-scoped facts used to decide whether and where an Asset participates in an optimization run.
_Avoid_: Options, profile settings

**Routing Disposition**:
The outcome carried by a Routing Decision: route the Asset, skip the recognized Asset for a stated reason, or report that the path is unsupported.
_Avoid_: Status, result code

**Routed Asset Phase**:
The coarse stage of an Optimization Run in which one Routed Asset performs its work: Archive extraction or Loose Asset processing. It categorizes a single Asset, unlike Run Phase, which is a stage of the whole run.
_Avoid_: Run Phase, step, stage

**Routing Policy Request**:
The execution mode and closed set of requested work from which one Routing Policy is compiled. It is not a Run Request: it carries no Mod Selection, Archive Precedence, profile identity, or Work Choices.
_Avoid_: Run Request, options

**Routed Asset**:
A recognized Asset assigned to a Routed Asset Phase and optimizer by its Routing Decision. Only Routed Assets count as scheduled work and contribute to progress totals.
_Avoid_: Queued file, eligible input

**Asset Operation**:
A closed description of work carried by a Routed Asset, such as extraction, optimization, conversion, or Mesh Reference Maintenance.
_Avoid_: Option flag, optimizer setting

**Skip Reason**:
A stable category explaining why Routing Policy excludes a recognized Asset. A disabled Asset Kind, when none of its Variants has work, takes precedence over an excluded Asset Variant, when its Kind has other work.
_Avoid_: Log message, error text
