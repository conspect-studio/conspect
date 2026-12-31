import unittest
from pathlib import Path
from xml.etree import ElementTree as ET

from inspect_iso_manifest import check_manifest


class ManifestTest(unittest.TestCase):
    def setUp(self):
        self.source = (Path(__file__).resolve().parents[1] / 'app/src/main/AndroidManifest.xml').read_bytes()
        self.root = ET.fromstring(self.source)
        self.root.set('package', 'studio.conspect.cast.tv')
        self.a = '{http://schemas.android.com/apk/res/android}'
        self.sdk = ET.SubElement(self.root, 'uses-sdk', {self.a+'minSdkVersion': '24', self.a+'targetSdkVersion': '36'})

    def reject(self):
        with self.assertRaises(ValueError):
            check_manifest(ET.tostring(self.root))

    def test_unmerged_source_is_not_evidence(self):
        with self.assertRaises(ValueError):
            check_manifest(self.source)

    def test_platform_permissions_are_explicit_and_not_version_capped(self):
        for permission in self.root.findall('uses-permission'):
            self.root.remove(permission)
            self.reject()
            self.root.append(permission)
            permission.set(self.a+'maxSdkVersion', '32')
            self.reject()
            del permission.attrib[self.a+'maxSdkVersion']
        for tag in ('uses-permission', 'uses-permission-sdk-23', 'uses-permission-sdk-m'):
            extra = ET.SubElement(self.root, tag, {self.a+'name': 'android.permission.READ_MEDIA_VIDEO'})
            self.reject()
            self.root.remove(extra)
        ET.SubElement(self.root, 'uses-permission', {
            self.a+'name': 'studio.conspect.cast.tv.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION'})
        self.assertEqual(check_manifest(ET.tostring(self.root)), 36)

    def test_bundletool_live_service_mask_is_exact(self):
        service, = [s for s in self.root.find('application').findall('service')
                    if s.get(self.a+'name') == '.live.service.LiveService']
        service.set(self.a+'name', 'studio.conspect.cast.tv.live.service.LiveService')
        key = self.a+'foregroundServiceType'
        service.set(key, '0x000000c2')
        self.assertEqual(36, check_manifest(ET.tostring(self.root)))
        for bad in ('0x000000c0', '0x00000082', '0x00000042', '0x000000ca', '0x000000c2|location', '0x000000c2junk'):
            with self.subTest(mask=bad):
                service.set(key, bad)
                self.reject()

    def test_live_service_is_private_with_exactly_its_types(self):
        app = self.root.find('application')
        service, = [s for s in app.findall('service') if s.get(self.a+'name') == '.live.service.LiveService']
        service.set(self.a+'exported', 'true'); self.reject(); service.set(self.a+'exported', 'false')
        service.set(self.a+'foregroundServiceType', 'camera|microphone|mediaPlayback|location'); self.reject()
        service.set(self.a+'foregroundServiceType', 'camera|microphone|mediaPlayback')
        ET.SubElement(service, 'intent-filter'); self.reject()
        service.remove(service.find('intent-filter'))
        app.remove(service); self.reject()

    def test_require_explicit_backup_and_cleartext_opt_out(self):
        app = self.root.find('application')
        for name in ('allowBackup', 'usesCleartextTraffic'):
            del app.attrib[self.a+name]
            self.reject()
            app.set(self.a+name, 'true')
            self.reject()
            app.set(self.a+name, 'false')

    def test_private_activities_cannot_gain_filter_or_public_alias(self):
        app = self.root.find('application')
        for activity in app.findall('activity'):
            name = activity.get(self.a+'name')
            if not name.startswith('.iso.'):
                continue
            group = ET.SubElement(activity, 'intent-filter')
            self.reject()
            activity.remove(group)
            for target in (name, 'studio.conspect.cast.tv'+name):
                alias = ET.SubElement(app, 'activity-alias', {self.a+'name': '.Other', self.a+'targetActivity': target})
                self.reject()
                alias.set(self.a+'exported', 'true')
                self.reject()
                app.remove(alias)

    def test_additional_iso_components_cannot_create_public_entry_points(self):
        app = self.root.find('application')
        for tag in ('activity', 'service', 'receiver', 'activity-alias'):
            for prefix in ('.iso.', 'studio.conspect.cast.tv.iso.'):
                with self.subTest(tag=tag, prefix=prefix):
                    component = ET.SubElement(app, tag, {self.a+'name': prefix+'Review'})
                    try:
                        if tag == 'activity-alias':
                            component.set(self.a+'targetActivity', '.MainActivity')
                        self.reject()
                        component.set(self.a+'exported', 'true')
                        self.reject()
                        component.set(self.a+'exported', 'false')
                        self.assertEqual(check_manifest(ET.tostring(self.root)), 36)
                        ET.SubElement(component, 'intent-filter')
                        self.reject()
                    finally:
                        app.remove(component)

    def test_provider_must_be_explicitly_private(self):
        provider = ET.SubElement(self.root.find('application'), 'provider')
        self.reject()
        provider.set(self.a+'exported', 'true')
        self.reject()
        provider.set(self.a+'exported', 'false')
        self.assertEqual(check_manifest(ET.tostring(self.root)), 36)

    def test_relative_and_expanded_names(self):
        for target in (36, 37):
            self.sdk.set(self.a+'targetSdkVersion', str(target))
            self.assertEqual(check_manifest(ET.tostring(self.root)), target)
            for activity in self.root.findall('application/activity'):
                name = activity.get(self.a+'name')
                if name.startswith('.'):
                    activity.set(self.a+'name', 'studio.conspect.cast.tv'+name)

    def test_reject_wrong_package_and_sdk(self):
        self.root.set('package', 'studio.conspect.cast.tv.debug')
        self.reject()
        self.root.set('package', 'studio.conspect.cast.tv')
        for key, value in [('targetSdkVersion', '35'), ('targetSdkVersion', 'preview'),
                           ('minSdkVersion', '23'), ('minSdkVersion', '25')]:
            attr = self.a+key
            old = self.sdk.get(attr)
            self.sdk.set(attr, value)
            self.reject()
            self.sdk.set(attr, old)
        self.root.append(self.sdk)
        self.reject()

    def test_optional_feature_cannot_be_missing_implicit_or_required(self):
        for feature in self.root.findall('uses-feature'):
            self.root.remove(feature)
            self.reject()
            self.root.append(feature)
            del feature.attrib[self.a+'required']
            self.reject()
            feature.set(self.a+'required', 'true')
            self.reject()
            feature.set(self.a+'required', 'false')
        ET.SubElement(self.root, 'uses-feature', {self.a+'name': 'android.hardware.camera.front'})
        self.reject()

    def test_rejects_the_debug_live_lab(self):
        import xml.etree.ElementTree as ET
        app = self.root.find('application')
        lab = ET.SubElement(app, 'activity', {self.a+'name': '.live.lab.LiveLabActivity', self.a+'exported': 'false'})
        self.reject()
        app.remove(lab)

    def test_live_watchdog_is_private_and_in_its_own_process(self):
        dog = next(s for s in self.root.findall('application/service') if s.get(self.a+'name') == '.live.service.LiveWatchdog')
        for attr, value in ((self.a+'exported', 'true'), (self.a+'process', ''), (self.a+'foregroundServiceType', 'camera')):
            old = dog.get(attr)
            dog.set(attr, value)
            self.reject()
            if old is None: del dog.attrib[attr]
            else: dog.set(attr, old)

    def test_private_iso_and_exported_launchers(self):
        for activity in self.root.findall('application/activity'):
            old = activity.get(self.a+'exported')
            activity.set(self.a+'exported', 'true' if old == 'false' else 'false')
            self.reject()
            activity.set(self.a+'exported', old)
            for category in activity.findall('intent-filter/category'):
                name = category.get(self.a+'name')
                if 'LAUNCHER' in name:
                    category.set(self.a+'name', 'other')
                    self.reject()
                    category.set(self.a+'name', name)

    def test_both_launcher_predicates_must_share_one_filter(self):
        activity = self.root.find('application/activity[intent-filter]')
        original = activity.find('intent-filter')
        action = original.find('action')
        original.remove(action)
        ET.SubElement(activity, 'intent-filter').append(action)
        self.reject()

    def test_disabled_routes_and_debuggable_application_are_not_release_evidence(self):
        app = self.root.find('application')
        for component in [app, *app.findall('activity')]:
            component.set(self.a+'enabled', 'false')
            self.reject()
            del component.attrib[self.a+'enabled']
        app.set(self.a+'debuggable', 'true')
        self.reject()

    def test_the_oauth_redirect_is_the_only_extra_entry_point(self):
        account = next(x for x in self.root.findall('application/activity') if x.get(self.a+'name') == '.live.ui.AccountActivity')
        data = account.find('intent-filter/data')
        for attr, value in ((self.a+'path', '/'), (self.a+'scheme', 'https'), (self.a+'host', 'evil.example')):
            old = data.get(attr)
            data.set(attr, value)
            self.reject()
            if old is None: del data.attrib[attr]
            else: data.set(attr, old)
        extra = ET.SubElement(account, 'intent-filter')
        ET.SubElement(extra, 'action', {self.a+'name': 'android.intent.action.MAIN'})
        self.reject()
        account.remove(extra)
        check_manifest(ET.tostring(self.root))
