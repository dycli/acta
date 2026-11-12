# First-search comparison, no model: each bank question's words go to the
# Fable prototype (mem.py search) and to hippo2 recall; reports whether a
# source message id appears anywhere in the output and in BEST MATCHES.
import json, os, re, sqlite3, subprocess, sys, time
proto, hippo, bank_files = sys.argv[1], sys.argv[2], sys.argv[3:]
home = os.environ['HIPPO2_HOME']
ids = dict((int(u.split(':')[3]), i) for u, i in sqlite3.connect(home + '/memories/main.db').execute('select uid, i from m'))
back = {v: k for k, v in ids.items()}
def found(out, src, mapped):
    got = [int(x) for x in re.findall(r'^(?:-- (?:before|then): )?(\d+) ', out, re.M)] + [int(x) for x in re.findall(r'then (\d+) ', out)]
    if mapped: got = [back.get(x, -1) for x in got]
    best = out.split('LATEST MATCHES')[0].split('MORE MATCHES')[0]
    bgot = [int(x) for x in re.findall(r'^(\d+) ', best, re.M)]
    if mapped: bgot = [back.get(x, -1) for x in bgot]
    return bool(set(src) & set(got)), bool(set(src) & set(bgot))
tot = {'proto': [0, 0, 0.0], 'hippo2': [0, 0, 0.0]}; n = 0; diff = []
env = dict(os.environ, HV_DATA=os.path.expanduser('~/ark/hippo-climb/base'), HV_MEM=os.environ['PROTO_MEM'])
for bf in bank_files:
    for q in json.load(open(bf)):
        words = re.findall(r"[\w'-]+", q['q']); src = q['src']; n += 1
        r = {}
        for name, cmd, mapped in (('proto', ['python3', '-I', proto, 'search'] + words, False), ('hippo2', [hippo, 'recall'] + words, True)):
            t = time.time(); out = subprocess.run(cmd, capture_output=True, text=True, env=env).stdout; dt = time.time() - t
            a, b = found(out, src, mapped); tot[name][0] += a; tot[name][1] += b; tot[name][2] += dt; r[name] = (a, b)
        if r['proto'] != r['hippo2']: diff.append((q['id'], q['cat'], r))
for k, (a, b, dt) in tot.items(): print(f'{k}: source in output {a}/{n}, in best matches {b}/{n}, mean {1000*dt/n:.0f} ms per search (process start included)')
for d in diff: print('differs', d)
