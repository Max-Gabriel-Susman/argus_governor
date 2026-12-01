# The decoder input

The Argus decoder's four reach directions, decoded from replayed neural recordings, become the four [step commands](../README.md#commands-to-the-host) an operator can send the primary host. A front end runs the decoder's saved model on the Argus receiver's frames, a filter decides when its output counts, and an adapter sends what the filter fires to the host's command port. The host steps the setpoints it holds and sends a fresh lease. Nothing reaches the gateway or the node but leases, so every protective limit stays in force: only the host issues leases, the site clamps and ramps whatever it's told, the host holds its last setpoints when the decoder goes quiet, and the site ramps to 0 W and 0 var when the host stops.

Everything below is built and tested on its own. The bench run that joins it to the live Argus stack, [terminal by terminal](#the-bench-run), hasn't been run yet, and nothing here claims a result from it.

## What it isn't

It's a bench demonstration on replayed macaque data: session indy_20161005_06 from O'Doherty, Cardoso, Makin and Sabes, CC-BY-4.0 ([the data](#the-data)). It isn't a medical or assistive device, and it makes no claims about users: the commands follow what the monkey in the recording reached for.

The data has no rest state, so the sweep can't measure how often the filter fires when nobody is reaching. The live replay runs a model fitted on the same session it replays, so whatever a live run fires says little about accuracy. The sweep's cross-validated numbers, on bins each model never saw, are the measure.

CI covers the core's reactive power rules, the host's stepping, the filter, and the adapter's parsing and sending (against a stand-in for the host's command port, in a test). It doesn't cover ROS, the dataset or the pickle. The Python in `decoder/` has its own tests, run by hand.

Nothing in the Argus repositories changes, and there's no new repository: the decoder input is two crates and `decoder/` in this one. It only reads from Argus: the receiver's topic, `argus_core`'s message type, argus_sim's `tools/decode_test.py`, and the saved model.

## The four commands, and where they come from

The decoder classifies each 50 ms bin of neural data (20 bins a second) into one of four reach directions and gives a probability for each. Its labels come from `labels_for` in argus_sim's `tools/decode_test.py`, which quantizes the angle from the cursor to the target at each bin's center, and `argus_inference`'s decoder node labels the same way and names the classes. Each class becomes one command:

| Class | Reach | Angle to the target | Command | Step | Range |
| --- | --- | --- | --- | --- | --- |
| 0 | right (+x) | -45 to 45 degrees | `reactive-up`: inject more, or absorb less | +550 var | to 2200 var injecting |
| 1 | up (+y) | 45 to 135 degrees | `real-up`: discharge more | +500 W | to 5000 W discharging |
| 2 | left (-x) | 135 degrees round to -135 | `reactive-down`: absorb more, or inject less | -550 var | to 2200 var absorbing |
| 3 | down (-y) | -135 to -45 degrees | `real-down`: discharge less, then charge | -500 W | to 5000 W charging |

`governor_intent::Intent` has the order and these sources in its docs. Each command is one step, and the opposite command undoes it, so a command the filter fires by mistake costs one step. Real power is what leases always set. Reactive power is the inverter's other output, and where the two together would exceed the bench inverter's 5 kVA rating, reactive power gives way, so every real-power promise stays as it was. The host's stepping rules are in the README, under [Commands to the host](../README.md#commands-to-the-host).

## The path

```text
Argus stack (unchanged)                       this repository
──────────────────────                        ─────────────────────────────────────────────
receiver → /argus/sensors/neural_telemetry ─► decoder/front_end.py   the saved model, one line per bin
                                                │ stdin
                                                ▼
                                              governor_input         governor_intent's filter
                                                │ one step command, loopback TCP
                                                ▼
                                              governor_upstream      steps its setpoints, sends a fresh lease
                                                │ leases
                                                ▼
                                              governor_gateway       the core: clamps, ramps, lapses
```

Argus's own decoder node keeps running beside the front end, on the same topic, and its `/cmd_vel` goes where it always did.

## The filter

`governor_intent` decides when the decoder's output counts as a command. It's fed one bin at a time, the four probabilities or a missed frame, and fires a command only when all of these hold:

- one class is the most probable in at least k of the last n bins;
- that class's mean probability over the window is at the threshold or above. Each class's probability is first divided by the decoder's prior for it and the four renormalized, so a class the decoder saw more often in training gets no head start, and "most probable" above means the same. For LDA, the decoder's classifier, that's exactly the probability it would give with equal priors. A missed bin adds nothing to the mean, which is still taken over all n bins;
- at least the waiting period has passed since the last command;
- the input isn't stale: a run of missed bins clears the window, and nothing fires until it's full again.

A frame with a probability that's NaN, infinite or negative, or whose probabilities sum too far from 1, counts as a missed frame, so bad input never fires a command. The filter counts bins, never seconds, so an offline replay and a live run of the same bins give the same commands. Like the core, it does no I/O and needs no allocator. Its parameters, with their defaults and the adapter's options for them:

| Parameter | Default | Adapter option | Where the default comes from |
| --- | --- | --- | --- |
| k, the bins of the window one class must win | 15 | `--agree` | the [sweep](#the-sweep) |
| n, the window | 20 bins (1 s) | `--window` | a starting value, not swept |
| the threshold | 0.5 | `--threshold` | the sweep |
| the waiting period | 100 bins (5 s) | `--wait` | the sweep |
| missed bins in a row that make the input stale | 3 | `--stale` | a starting value, not swept |
| how far from 1 a frame's probabilities may sum | 0.01 | `--tolerance` | a starting value, not swept |

k must be more than half of n, so only one class can ever win, and the window is at most 64 bins. Its unit tests are in `crates/intent/src/lib.rs`, and its property tests, described under [Property tests](../README.md#property-tests) in the README, in `crates/intent/tests/properties.rs`.

## The adapter

`governor_input` runs the filter on the host's machine. It reads the decoder's output on stdin, one line per bin, and sends each command the filter fires to the host's [command port](../README.md#commands-to-the-host). The first line is the decoder's priors, once, and every line after it is one bin: `frame` and the four class probabilities in the decoder's class order, or `missed` for a bin with no frame:

```text
priors 0.172 0.369 0.304 0.156
frame 0.0712 0.8013 0.0921 0.0354
missed
```

Words are separated by spaces or tabs, and a CR before the newline is ignored. A line that's neither a frame nor `missed` (an empty line, a word it doesn't know, the wrong count of numbers, something that isn't a number, or a line over 1024 bytes) is reported on stderr with its line number and counts as a missed bin. So bad input never fires a command, three bad lines in a row make the input stale like three missed frames, and the filter's bin numbers are always the line numbers less two. Numbers that parse but aren't probabilities, such as `NaN` or a negative, are the filter's to refuse. Input that doesn't start with a usable priors line stops the adapter with exit status 2, before it reads anything else.

Each command fired is printed on stdout, the same in both modes:

```text
bin 931 real-up votes 15 confidence 0.5143180084096342
```

With `--to`, a loopback address, each command then goes to the host, one connection per command, and the host's reply goes to stderr. A command the host can't take (the port is closed, or no reply within 2 s) is reported and dropped, never kept for later, since a late step is worse than a missed one. With `--offline` it sends nothing, so the sweep runs exactly the code a live run does. At the end of its input it prints a count of the bins, frames, missed and bad lines, and commands on stderr:

```bash
cargo run -p governor_input -- --help
cargo run -p governor_input -- --offline < probabilities.txt
```

The tests send to a stand-in for the command port over loopback sockets. What the adapter does when its input or the host fails is in [failure-modes.md](failure-modes.md#the-decoder-inputs-adapter).

## The front end

`decoder/front_end.py` is the live end of the decoder input. It subscribes to the Argus receiver's topic, `/argus/sensors/neural_telemetry`, runs the decoder's saved model on each frame, and writes the adapter's lines on stdout: the model's priors first, then one line per bin. The model is the pickle argus_sim's `tools/decode_test.py --save-model` writes, the one Argus's own decoder node loads. Unpickling runs code, so it should only ever be a pickle you made. The front end refuses, before it writes anything, a model whose classes aren't exactly 0 to 3, whose input isn't 192 wide, whose layout isn't a frame's two fields (threshold crossings and spike-band power) over its 96 channels, or that has no priors to send.

Each frame's features go in the order the model's layout gives, which is the order decode_test stacked them in when it fitted the model: for the saved model, the 96 channels' crossings, then their 96 mean-square powers, as 32-bit floats. The frame carries power as mean-square already, which is what decode_test fits on. The probabilities are written in full, so the adapter reads back the same numbers the model gave.

The front end keeps the bins as the board made them, from each frame's `sample` field, which is the bin's number. That comes from the Arty firmware: its main loop sends each frame with `argus_send_frame(bin, ...)`, and its comment says the sample on the wire is the bin number and `t` the bin's time at the sweep rate. The firmware isn't in the Argus workspace, but argus_bringup's README agrees: its healthy log shows the decoder node at `sample=209 t=10.446`, about 20 frames a second, and 209 bins of 50 ms is 10.45 s. So by default each frame should be 1 after the last. `--bin-samples` sets another step, such as 1500 for a source that carries the board's sample index instead (argus_sim's fabric closes a bin every 1500 samples). The topic is best effort, so frames can be lost: a step of several bins on that grid writes a `missed` line for each lost bin before the frame, and three of them make the filter's input stale. A repeated frame is dropped. A step backwards, as from a restarted board, writes 1200 `missed` lines (one minute of bins), which clears the window and outlasts any waiting period, and so does any gap longer than that, and, with a step above 1, a step off the grid. With the default step of 1 nothing is off the grid, so a step backwards reads as a gap longer than 1200 bins: the lines written are the same, but it isn't counted as a jump. A frame with no channels, or with a channel count other than the model's, is a `missed` line too, never a guess. The front end has no clock of its own, so if frames stop altogether it writes nothing, nothing fires, and the host holds its setpoints. At the end it prints its counts on stderr: bins, frames, missed bins, repeated frames dropped, and jumps off the grid.

```bash
python3 decoder/front_end.py --help
```

It needs a shell with ROS 2 and the Argus workspace sourced, for rclpy and Argus's message type. Its tests don't: the ROS part is a few lines around plain functions (the model checks, the feature layout, the bin grid and the lines), and the tests run those with small models made in the test, never the real pickle. One fits its model with decode_test's own `save_model` and checks that each frame gets the vector that model was fitted on, and one pipes the front end's lines through the real adapter. Its failure modes are in [failure-modes.md](failure-modes.md#the-decoder-inputs-front-end).

## Probabilities for the sweep

The sweep needs the decoder's output on bins it wasn't fitted to. `decoder/cv_probabilities.py` makes it, offline, from the recorded session the Argus decoder is trained on. It imports argus_sim's `tools/decode_test.py` from its path and takes everything from it: the bins, the labels, the features decode_test cached beside the recording, and the classifier (a StandardScaler, then LDA). Its defaults are the settings argus_sim gives for the saved model: crossings at 3.5 sigma and spike-band power, 192 features, and LDA with shrinkage. The session is split into contiguous folds, 5 by default, never shuffled, and each fold's bins get the probabilities of a model fitted on the other folds. The output is one CSV file, one row per bin: its index and time, its fold, its true class, the four probabilities, and the priors of the model that held it out, which the filter divides out. It runs on the system's Python 3 with numpy, scikit-learn and h5py, as decode_test does:

```bash
python3 decoder/cv_probabilities.py --out ~/cv_probabilities.csv
python3 -m unittest discover -s decoder -v   # the tests, on synthetic data
```

It refuses an output path inside the repository: the data and what's made from it are never committed. On the full session it gives 7,451 bins and 51.0% accuracy over the five folds (47.0% to 54.2% per fold), against 36.9% for always picking the most common class. That's a little under decode_test's own 53.5%, whose folds are shuffled, so a held-out bin there has neighbors 50 ms away in the training set.

## The sweep

`decoder/sweep.py` picks the filter's defaults. It feeds those probabilities through `governor_input --offline`, so every command it counts is one the adapter printed, with no second copy of the filter. Each fold goes through its own run, since each comes from a different model: the filter starts empty, and divides out that fold's priors, or equal priors (0.25 each, which leaves the decoder's probabilities as they are). By default the grid is k from 11 to 20 of a 20-bin window, thresholds from 0.3 to 0.7 by 0.05, and waiting periods from 20 to 100 bins by 20, each with both sets of priors: 900 settings, 4,500 runs. For each setting it reports the commands a minute, in all and by kind, and judges each command against the true labels of the 20 bins up to the one it fired on: the share in the window's majority direction, the share in the opposite direction (wrong way), the share at right angles, and the share fired where two labels tie. Beside that it gives each class's share of the commands, against its share of the labels:

```bash
cargo build --release -p governor_input
python3 decoder/sweep.py --probabilities ~/cv_probabilities.csv            # the best for each k
python3 decoder/sweep.py --probabilities ~/cv_probabilities.csv --all --out ~/sweep.csv
```

A run that fails, reads a different count of bins, finds a bad line or prints a line the sweep can't read stops it, rather than counting it as no commands. Its tests use a stand-in for the adapter, and two run the real one from the release build, skipped if it isn't built.

### The rule

With the decoder's priors divided out, as the front end gives them, and at least two commands a minute: the lowest wrong-way share. On a tie, the highest share in the majority direction, then the most commands a minute, then the larger k, threshold and waiting period, the more cautious setting. The rule only picks among settings with the decoder's priors, since those are what the front end sends. Equal priors are swept for comparison.

### The table

On the five folds (7,451 bins of 50.01 ms, 6.2 minutes; labels 17.5% right, 36.9% up, 30.2% left and 15.3% down), the setting the rule picks for each k and each set of priors. `/min` is commands a minute over every bin; P+, P-, Q+ and Q- are `real-up`, `real-down`, `reactive-up` and `reactive-down` a minute; `match`, `wrong`, `side` and `none` are the shares of commands in the window's majority direction, the opposite one, at right angles, and where two labels tie; the last four columns are each class's share of the commands. Shares are in percent.

```text
priors   k  thr  wait  cmds  /min    P+   P-   Q+   Q-  match wrong side none  cmd%    R    U    L    D
default 11 0.45    60    81  13.0   6.3  2.9  1.1  2.7    77     1   21    1         9   48   21   22
default 12 0.35    60    94  15.1   5.6  3.7  1.6  4.2    82     1   16    1        11   37   28   24
default 13 0.35    40    92  14.8   6.6  2.9  1.3  4.0    82     1   15    2         9   45   27   20
default 14 0.55    40    25   4.0   2.3  0.8  0.0  1.0    96     0    4    0         0   56   24   20
default 15 0.50   100    28   4.5   2.6  0.5  0.3  1.1    96     0    4    0         7   57   25   11
default 16 0.55    40    17   2.7   1.3  0.6  0.0  0.8    94     0    6    0         0   47   29   24
default 17 0.55    20    13   2.1   1.0  0.5  0.0  0.6    92     0    8    0         0   46   31   23
equal   11 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   12 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   13 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   14 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   15 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   16 0.65    60    18   2.9   2.6  0.2  0.0  0.2    94     0    6    0         0   89    6    6
equal   17 0.65   100    15   2.4   2.1  0.2  0.0  0.2    93     0    7    0         0   87    7    7
equal   18 0.65   100    13   2.1   1.8  0.2  0.0  0.2    92     0    8    0         0   85    8    8
```

No setting reaches two commands a minute at k 18 to 20 with the decoder's priors, or at k 19 and 20 with equal ones, so those rows are missing. The rule picks k 15, threshold 0.5 and a wait of 100 bins (5 s), the filter's defaults: 28 commands, 4.5 a minute (2.6 `real-up`, 0.5 `real-down`, 0.3 `reactive-up` and 1.1 `reactive-down`), 27 of them in the majority direction, none the wrong way, and one at right angles. The same grid with waits up to 200 bins picks the same setting.

### Reading it

These numbers come from 28 commands in six minutes of one session, so they're coarse: one command more or less moves a share by 3 to 4 points, and several settings tie on no wrong-way commands at all. k 14, threshold 0.55 and a wait of 40 bins (24 of 25 in the majority direction) lost to the pick by one command's worth. Read the pick as one of a handful of settings about equally good on this data, not as a sharp optimum.

Even with the priors divided out, the commands lean to up (57% of them, against 37% of the labels) and away from right (7% against 17.5%), so on the bench real power will mostly go up and reactive power mostly down. With equal priors the lean is far stronger: the settings the rule picks among them give 85 to 89% `real-up`, which is why the priors are divided out. The window's majority over 20 bins lags a reach that has just changed direction, so a right command just after a turn can count as at right angles or the wrong way. The session has no rest state, so the sweep can't say how often the filter fires when nobody is reaching, and it says nothing about anyone but the monkey in the recording.

## The bench run

The demo joins the Argus stack, as it is, to the host and the gateway, through the front end and the adapter. It needs the Arty Z7-20 and the host machine argus_bringup's README describes, and five terminals. It hasn't been run yet: this is the plan for it, and nothing here claims a result from it.

**Terminal 1, the Argus stack.** Bring it up as argus_bringup's README says, with the saved model:

```bash
source /opt/ros/humble/setup.bash && source ~/Documents/argus_ws/install/setup.bash
ros2 launch argus_bringup argus.launch.py program:=true model:=$HOME/argus_model.pkl
```

Wait until it looks the way that README's "What healthy looks like" shows: the receiver's `frames ok` climbing by 100 every 5 s, and the decoder node's `intent=` line once a second.

**Terminal 2, the host,** with its command port, starting from 0 W and 0 var so every command has room:

```bash
cargo run -p governor_upstream -- --commands 127.0.0.1:7422 --setpoint 0
```

**Terminal 3, the gateway,** on the host's JSON-lines link, with its store under `target/`:

```bash
cargo run -p governor_gateway -- --uplink json --store target/bench-telemetry.db
```

Its status line should show the lease, at 0 W and 0 var. The host and the gateway come before the adapter, since a command the host can't take is dropped, not kept.

**Terminal 4, the frames' step.** Before starting the front end, check how far apart the frames' `sample` fields are, from a shell sourced as in terminal 1:

```bash
ros2 topic echo /argus/sensors/neural_telemetry | grep '^sample:'
```

Press Ctrl-C after a few lines. They should go up by 1, since the firmware numbers the bins (see [the front end](#the-front-end)), and that's the front end's default. If they go up by 1500 instead, start the front end below with `--bin-samples 1500`. With a wrong step above 1 every frame is a jump off the grid: the front end writes only `missed` lines, says so on stderr ("if every frame says this, check --bin-samples"), and nothing ever fires. With the default step on frames 1500 apart, every frame follows a gap longer than 1200 bins and gets 1200 `missed` lines before it, so the input stays stale and nothing fires either, but nothing is reported on stderr: the front end's counts at the end show 1200 missed bins for each frame.

**Terminal 5, the front end and the adapter,** from the repository, in a shell sourced as in terminal 1:

```bash
cargo build --release -p governor_input
python3 decoder/front_end.py --model ~/argus_model.pkl | target/release/governor_input --to 127.0.0.1:7422
```

(adding `--bin-samples 1500` to the front end if terminal 4 said so). What to watch:

- the adapter prints each command on stdout (`bin 931 real-up votes 15 confidence ...`) and the host's reply on stderr (`held 500 W, 0 var`);
- the host logs each command and sends the gateway a fresh lease at once;
- the gateway's status line moves 500 W or 550 var per command, at the ramp rate;
- a command past a range or the rating gets `refused: ...` from the host, and nothing changes. Given the sweep's lean to up, real power may well reach 5000 W and stay there.

To stop, press Ctrl-C in terminal 5: the front end and the adapter each print their counts on stderr. Then stop the host in terminal 2. The gateway's lease lapses 6 s after the last renewal, and its output ramps to 0 W and 0 var. Then stop the gateway and the stack.

Since the live model was fitted on the session the stack replays, what fires in this run isn't a measure of the filter or the decoder: the sweep's numbers above are. The run shows the pieces working together.

### Over Sparkplug

The same run can go through the broker instead, the way it will with Ignition as the primary host: the adapter as its own edge node, `argus-input`, and the host and the gateway in their Sparkplug modes. Only terminals 2, 3 and 5 change, and a terminal for the broker comes first. This hasn't been run on the bench either; the pieces are tested against the bench's broker (see the README's [stand-in host's Sparkplug mode](../README.md#the-stand-in-hosts-sparkplug-mode) and [the decoder adapter as an edge node](../README.md#the-decoder-adapter-as-an-edge-node)).

**The broker,** with certificates for the site, the host and the adapter in a directory outside the repository:

```bash
scripts/make-certs.sh /tmp/governor-certs bench-1 host argus-input
scripts/broker.sh /tmp/governor-certs
```

**Terminal 2, the host,** taking the adapter's steps:

```bash
cargo run -p governor_upstream -- --uplink sparkplug --certs /tmp/governor-certs --input-node argus-input --setpoint 0
```

**Terminal 3, the gateway,** on its default uplink:

```bash
cargo run -p governor_gateway -- --certs /tmp/governor-certs --store target/bench-telemetry.db
```

**Terminal 5, the front end and the adapter:**

```bash
cargo build --release -p governor_input
python3 decoder/front_end.py --model ~/argus_model.pkl | target/release/governor_input --sparkplug --certs /tmp/governor-certs
```

The adapter waits for the host's STATE to say online, then publishes its NBIRTH. Each command it fires is logged on stderr as `sent as step N` while the node is born, or as not sent while it isn't, and the host logs `a step from the decoder adapter: held ...` and sends the gateway a fresh lease at once. A step the host has taken already, or one from another run of the adapter, is logged as skipped and changes nothing. If the host stops, the adapter publishes its NDEATH and drops every command until the host is back, rather than keeping them for later.

## The data

J. E. O'Doherty, M. M. B. Cardoso, J. G. Makin and P. N. Sabes, "Nonhuman Primate Reaching with Multichannel Sensorimotor Cortex Electrophysiology", Zenodo, doi:10.5281/zenodo.583331 (CC-BY-4.0): session indy_20161005_06, whose cursor and target positions give the labels. Its broadband recording, from which the features are computed, is in the companion record doi:10.5281/zenodo.1419774. The data isn't in this repository. Both are listed in [references.md](references.md).
