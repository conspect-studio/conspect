"""Read a single raw LabKeyProof transcript on stdin. Never print the transcript or infer custody."""
import re
import sys


def level(text):
    lines = [line for line in text.splitlines() if line.strip()]
    codes, blocks, fields = [], [], {}
    status = 'INSTRUMENTATION_STATUS: '
    for index, line in enumerate(lines):
        if line.startswith(status):
            key, sep, value = line[len(status):].partition('=')
            if not sep or key in fields or key not in {'class', 'test', 'numtests', 'current', 'id', 'stream', 'lab_key'}:
                raise ValueError()
            if key == 'stream' and value != ('.' if len(codes) == 2 else ''):
                raise ValueError()
            fields[key] = value
        elif (not codes and index and lines[index-1] == status+'stream='
              and line == 'studio.conspect.cast.tv.link.LabKeyProof:'):
            continue
        elif line.startswith('INSTRUMENTATION_STATUS_CODE: '):
            codes.append(line.split(': ', 1)[1])
            blocks.append(fields)
            fields = {}
        elif line.startswith('INSTRUMENTATION_RESULT: stream='):
            break
        else:
            raise ValueError()
    else:
        raise ValueError()
    if fields or codes != ['1', '2', '0']:
        raise ValueError()
    for block in (blocks[0], blocks[2]):
        if (block.get('class') != 'studio.conspect.cast.tv.link.LabKeyProof'
                or block.get('test') != 'hardwareLevelOnIsolatedDevice' or block.get('numtests') != '1'
                or block.get('current', '1') != '1' or 'lab_key' in block):
            raise ValueError()
    match = re.fullmatch(r'b721d8a9,(tee|strongbox),opaque,verified,changed-rejected,deleted,stale-rejected',
                         blocks[1].get('lab_key', ''))
    tail = lines[index:]
    if (not match or len(blocks[1]) != 1 or len(tail) != 4 or tail[0] != 'INSTRUMENTATION_RESULT: stream='
            or not re.fullmatch(r'Time: [0-9]+(?:[.,][0-9]+)?', tail[1])
            or tail[2:] != ['OK (1 test)', 'INSTRUMENTATION_CODE: -1']):
        raise ValueError()
    return match.group(1)


if __name__ == '__main__':
    try:
        raw = sys.stdin.buffer.read(65537)
        if len(raw) > 65536:
            raise ValueError()
        result = level(raw.decode('utf-8'))
    except (ValueError, OSError):
        sys.exit('No clean LabKeyProof result. Do not publish the raw transcript.')
    print('LabKeyProof transcript only:', result, '— physical custody and isolation require separate confirmation.')
