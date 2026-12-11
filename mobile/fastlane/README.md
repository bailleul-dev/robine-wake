fastlane documentation
----

# Installation

Make sure you have the latest version of the Xcode command line tools installed:

```sh
xcode-select --install
```

For _fastlane_ installation instructions, see [Installing _fastlane_](https://docs.fastlane.tools/#installing-fastlane)

# Available Actions

## iOS

### ios signing

```sh
[bundle exec] fastlane ios signing
```

Installs the App Store certificate and profiles. `readonly:false` creates the missing ones.

### ios sign_targets

```sh
[bundle exec] fastlane ios sign_targets
```

Signs each target of `project` with its match profile. `targets`: { name => bundle identifier }; `configurations`: those to sign, ["Release"] by default.

### ios export_options

```sh
[bundle exec] fastlane ios export_options
```

Writes the ExportOptions.plist of an App Store export at `path`, signed with match's profiles.

### ios next_build

```sh
[bundle exec] fastlane ios next_build
```

The build number after the latest upload, failed ones included.

### ios testflight_upload

```sh
[bundle exec] fastlane ios testflight_upload
```

Sends `ipa` to TestFlight.

### ios beta

```sh
[bundle exec] fastlane ios beta
```

Build and upload a new Robine Wake beta to TestFlight

### ios build_ipa

```sh
[bundle exec] fastlane ios build_ipa
```

Build the App Store IPA without uploading it (build/ios/RobineWake.ipa)

----


## Android

### android verify

```sh
[bundle exec] fastlane android verify
```

Validate that the Play service account can reach the app

### android build

```sh
[bundle exec] fastlane android build
```

Build a signed Android App Bundle without uploading it

### android beta

```sh
[bundle exec] fastlane android beta
```

Build and upload a new Robine Wake release to a Google Play track (internal by default)

----

This README.md is auto-generated and will be re-generated every time [_fastlane_](https://fastlane.tools) is run.

More information about _fastlane_ can be found on [fastlane.tools](https://fastlane.tools).

The documentation of _fastlane_ can be found on [docs.fastlane.tools](https://docs.fastlane.tools).
