"""Check trusted merged release XML or `bundletool dump manifest --bundle=... --module=base` on stdin.

Structural checks only. The caller must verify artifact identity, build type and signing separately.
"""
import re
import sys
from xml.etree import ElementTree as ET


APP = 'studio.conspect.cast.tv'
A = '{http://schemas.android.com/apk/res/android}'
OPTIONAL = {'android.' + name for name in (
    'software.leanback', 'hardware.touchscreen', 'hardware.camera', 'hardware.camera.any',
    'hardware.camera.autofocus', 'hardware.microphone')}
PLATFORM = {'android.permission.' + name for name in (
    'CAMERA', 'RECORD_AUDIO', 'MODIFY_AUDIO_SETTINGS', 'INTERNET', 'ACCESS_NETWORK_STATE',
    # Live broadcast service (#1070): foreground service types, its notification, the partial wake lock while
    # live, and the battery-optimisation exemption request from the readiness check.
    'FOREGROUND_SERVICE', 'FOREGROUND_SERVICE_CAMERA', 'FOREGROUND_SERVICE_MICROPHONE',
    'FOREGROUND_SERVICE_MEDIA_PLAYBACK', 'POST_NOTIFICATIONS', 'WAKE_LOCK', 'REQUEST_IGNORE_BATTERY_OPTIMIZATIONS')}
LIMIT = 2 * 1024 * 1024


def require(ok, problem):
    if not ok:
        raise ValueError(problem)


def check_privacy(root, app):
    # Match the reviewed platform permission set, not private app-defined permissions.
    permissions = []
    for element in root:
        if not element.tag.startswith('uses-permission'):
            continue
        name = element.get(A+'name', '')
        if name.startswith('android.permission.'):
            require(element.tag == 'uses-permission' and A+'maxSdkVersion' not in element.attrib,
                    'conditional platform permission')
            permissions.append(name)
    require(sorted(permissions) == sorted(PLATFORM), 'unexpected platform permissions')
    require(app.get(A+'allowBackup') == app.get(A+'usesCleartextTraffic') == 'false',
            'backup or cleartext opt-out missing')
    for provider in app.findall('provider'):
        require(provider.get(A+'exported') == 'false', 'provider not explicitly private')
    iso_prefixes = ('.iso.', APP+'.iso.')
    for component in app:
        if component.tag not in ('activity', 'activity-alias', 'service', 'receiver'):
            continue
        if component.get(A+'name', '').startswith(iso_prefixes):
            require(component.get(A+'exported') == 'false' and not component.findall('intent-filter'),
                    'unexpected ISO entry point')
    services = [s for s in app.findall('service') if s.get(A+'name', '') in ('.live.service.LiveService', APP+'.live.service.LiveService')]
    require(len(services) == 1, 'missing live service')
    live, = services
    require(live.get(A+'exported') == 'false' and not live.findall('intent-filter'), 'live service not private')
    # bundletool 1.18.3 prints the compiled ServiceInfo flags instead of the merged XML names:
    # camera (0x40), microphone (0x80), mediaPlayback (0x02). Accept only that exact mask.
    types = live.get(A+'foregroundServiceType', '')
    require(types == '0x000000c2' or set(types.split('|')) == {'camera', 'microphone', 'mediaPlayback'},
            'unexpected live service types')
    # The debug-only LiveLab (#1070, emulator process-kill check) never ships.
    require(not any('.live.lab.' in c.get(A+'name', '') or c.get(A+'name', '').startswith('.live.lab')
                    for c in app), 'debug live lab in the manifest')
    dogs = [s for s in app.findall('service') if s.get(A+'name', '') in ('.live.service.LiveWatchdog', APP+'.live.service.LiveWatchdog')]
    require(len(dogs) == 1, 'missing live watchdog')
    dog, = dogs
    require(dog.get(A+'exported') == 'false' and not dog.findall('intent-filter') and dog.get(A+'process') == ':watchdog'
            and not dog.get(A+'foregroundServiceType'), 'live watchdog not private, separate and passive')
    for alias in app.findall('activity-alias'):
        target = alias.get(A+'targetActivity', '')
        require(not target.startswith(iso_prefixes), 'unexpected ISO alias')


def check_manifest(data):
    require(len(data) <= LIMIT, 'manifest too large')
    root = ET.fromstring(data)
    require(root.tag == 'manifest' and root.get('package') == APP, 'unexpected application ID')
    sdk, = root.findall('uses-sdk')
    target = sdk.get(A+'targetSdkVersion', '')
    require(sdk.get(A+'minSdkVersion') == '24' and re.fullmatch('[1-9][0-9]{1,2}', target)
            and int(target) >= 36, 'unexpected SDK levels')
    optional = set()
    for feature in root.findall('uses-feature'):
        name = feature.get(A+'name', '')
        if name in OPTIONAL or name.startswith(('android.hardware.camera.', 'android.hardware.touchscreen.')):
            require(feature.get(A+'required') == 'false', 'required sensor or device feature')
            optional.add(name)
    require(OPTIONAL <= optional, 'missing optional feature declaration')
    app, = root.findall('application')
    require(app.get(A+'debuggable', 'false') == 'false' and app.get(A+'enabled', 'true') == 'true',
            'debuggable or disabled application')
    check_privacy(root, app)
    activities = {}
    for activity in app.findall('activity'):
        name = activity.get(A+'name', '')
        if name.startswith('.'):
            name = APP + name
        require(name and name not in activities, 'ambiguous activity')
        activities[name] = activity
    for suffix, category in (('.iso.ui.IsoActivity', None), ('.iso.library.IsoLibraryActivity', None),
                             ('.live.ui.LiveActivity', None), ('.live.ui.AccountActivity', 'OAUTH'),
                             ('.link.ShellActivity', 'LAUNCHER'), ('.MainActivity', 'LEANBACK_LAUNCHER')):
        activity = activities.get(APP+suffix)
        require(activity is not None and activity.get(A+'enabled', 'true') == 'true', 'missing or disabled route')
        if category is None:
            require(activity.get(A+'exported') == 'false' and not activity.findall('intent-filter'),
                    'unexpected ISO entry point')
            continue
        if category == 'OAUTH':
            # The connected flow's sign-in (#1070): reachable ONLY as the registered OAuth redirect. Exactly one
            # filter: VIEW + DEFAULT + BROWSABLE, the private-use scheme and the exact callback path, no host.
            require(activity.get(A+'exported') == 'true', 'missing OAuth redirect')
            groups = activity.findall('intent-filter')
            require(len(groups) == 1, 'unexpected OAuth entry point')
            g, = groups
            require([x.get(A+'name') for x in g.findall('action')] == ['android.intent.action.VIEW'] and
                    sorted(x.get(A+'name') for x in g.findall('category')) ==
                    ['android.intent.category.BROWSABLE', 'android.intent.category.DEFAULT'] and
                    [dict(x.attrib) for x in g.findall('data')] ==
                    [{A+'scheme': APP, A+'path': '/oauth2/callback'}], 'unexpected OAuth entry point')
            continue
        require(activity.get(A+'exported') == 'true', 'missing exported launcher')
        require(any(any(a.get(A+'name') == 'android.intent.action.MAIN' for a in group.findall('action'))
                    and any(c.get(A+'name') == 'android.intent.category.'+category for c in group.findall('category'))
                    for group in activity.findall('intent-filter')), 'missing launcher filter')
    return int(target)


def main():
    try:
        target = check_manifest(sys.stdin.buffer.read(LIMIT + 1))
    except (ET.ParseError, ValueError, LookupError, OSError):
        print('Manifest check failed: expected unified merged release XML.', file=sys.stderr)
        return 1
    print(f'{APP}: min SDK 24, target SDK {target}; optional features, launchers and ISO exports checked.')
    return 0


if __name__ == '__main__':
    sys.exit(main())
