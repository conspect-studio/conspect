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
        self.sdk = ET.SubElement(self.root, 'uses-sdk', {self.a+'minSdkVersion': '23', self.a+'targetSdkVersion': '36'})

    def reject(self):
        with self.assertRaises(ValueError):
            check_manifest(ET.tostring(self.root))

    def test_unmerged_source_is_not_evidence(self):
        with self.assertRaises(ValueError):
            check_manifest(self.source)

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
        for key, value in [('targetSdkVersion', '35'), ('targetSdkVersion', 'preview'), ('minSdkVersion', '24')]:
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
