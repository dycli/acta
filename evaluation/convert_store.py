# Converts the hippo-climb base store (ids below the 98879 cut) into one
# Claude Code style JSONL so hippo2 can ingest it; uuid carries the original id.
import json, glob, os, sys
src, out = sys.argv[1], sys.argv[2]
os.makedirs(os.path.dirname(out), exist_ok=True)
rows = []
for f in glob.glob(src + '/main/*.jsonl'):
    for l in open(f):
        x = json.loads(l)
        if x['i'] < 98879 and x.get('text'): rows.append(x)
rows.sort(key=lambda x: x['i'])
with open(out, 'w') as o:
    for x in rows:
        k = x['kind']
        if k == 'user': t, c = 'user', x['text']
        elif k in ('talk', 'work', 'note'): t, c = 'assistant', [{'type': 'text', 'text': x['text']}]
        else: t, c = 'user', [{'type': 'tool_result', 'content': x['text']}]
        o.write(json.dumps({'type': t, 'uuid': str(x['i']), 'sessionId': 'climb', 'timestamp': x['date'], 'message': {'content': c}}) + '\n')
print(len(rows))
