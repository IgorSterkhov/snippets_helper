"""Portable contract checks for running a desktop-generated setup on a QA VM."""

import json
from pathlib import Path
import tempfile
import unittest


class GeneratedSetupTests(unittest.TestCase):
    def test_only_the_installed_helper_can_be_launched_with_the_issued_endpoint(self):
        import windows_mcp_settings_smoke as smoke

        with tempfile.TemporaryDirectory() as directory:
            helper = Path(directory) / "test helper.exe"
            other = Path(directory) / "other.exe"
            helper.touch()
            other.touch()
            endpoint = r"\\.\pipe\keyboard-helper-mcp-36f18bb1-2a79-4000-b1f3-a9d7e6865859"
            config = ("[mcp_servers.keyboard_helper]\n"
                      f"command = {json.dumps(str(helper))}\n"
                      f"args = {json.dumps(['--endpoint', endpoint])}\n"
                      'env_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]\n')
            self.assertEqual(smoke.validate_setup(config, helper, endpoint), "keyboard_helper")
            for bad in (config.replace(str(helper.name), str(other.name)),
                        config.replace("--endpoint", "--unknown"),
                        config.replace("KEYBOARD_HELPER_MCP_TOKEN", "PATH"),
                        config + 'env = { EXTRA = "unexpected" }\n',
                        config + '[other]\nvalue = true\n',
                        config.replace(str(helper.name), "absent.exe")):
                with self.subTest(), self.assertRaises(ValueError):
                    smoke.validate_setup(bad, helper, endpoint)


if __name__ == "__main__":
    unittest.main()
