# Apps and accessories: the mobile app (Expo), the website and the remote
# button (PlatformIO). Included by the Makefile; WITH_ENV loads .env.

MOBILE_DIR ?= mobile
EXPO_IPHONE_DERIVED_DATA ?= .derived/expo-iphone
EXPO_IPHONE_APP ?= $(EXPO_IPHONE_DERIVED_DATA)/Build/Products/Release-iphoneos/RobineWake.app
CHANGELOG ?=
BUILD_NUMBER ?=
VERSION_CODE ?=
PLAY_TRACK ?=
PLAY_ARGS = $(if $(strip $(CHANGELOG)),changelog:"$(CHANGELOG)") $(if $(strip $(VERSION_CODE)),version_code:"$(VERSION_CODE)") $(if $(strip $(PLAY_TRACK)),track:"$(PLAY_TRACK)")
ANDROID_JAVA_HOME ?= $(shell /usr/libexec/java_home -v 17 2>/dev/null)
IOS_BETA_ARGS = $(if $(strip $(CHANGELOG)),changelog:"$(CHANGELOG)") $(if $(strip $(BUILD_NUMBER)),build_number:"$(BUILD_NUMBER)")
HOMEBREW_RUBY_PREFIX := $(shell brew --prefix ruby 2>/dev/null)
BUNDLE ?= $(if $(HOMEBREW_RUBY_PREFIX),$(HOMEBREW_RUBY_PREFIX)/bin/bundle,bundle)
PLATFORMIO ?= uvx --from platformio platformio

.PHONY: site-dev site-build site-deploy ios-beta play-store android-bundle expo-test expo-build expo-web expo-iphone button-build button-upload button-monitor

site-dev:
	cd website && npm install && npm run dev

site-build:
	cd website && npm install && npm run build

# Cloudflare Pages. Needs CLOUDFLARE_API_TOKEN (Pages: Edit) and
# CLOUDFLARE_ACCOUNT_ID in .env; the project is created on the first deploy.
CF_PAGES_PROJECT ?= robine-wake
site-deploy: site-build
	@$(WITH_ENV) sh -c 'cd website && npx --yes wrangler@4 pages deploy dist --project-name "$(CF_PAGES_PROJECT)" --branch main --commit-dirty=true'

ios-beta:
	@$(WITH_ENV) bash -eu -o pipefail -c 'cd "$(MOBILE_DIR)" && "$(BUNDLE)" check >/dev/null 2>&1 || "$(BUNDLE)" install'
	@$(WITH_ENV) bash -eu -o pipefail -c 'cd "$(MOBILE_DIR)" && "$(BUNDLE)" exec fastlane ios beta $(IOS_BETA_ARGS)'

play-store:
	@$(WITH_ENV) bash -eu -o pipefail -c 'cd "$(MOBILE_DIR)" && "$(BUNDLE)" check >/dev/null 2>&1 || "$(BUNDLE)" install'
	@$(WITH_ENV) bash -eu -o pipefail -c 'export JAVA_HOME="$${JAVA_HOME_ANDROID:-$(ANDROID_JAVA_HOME)}"; cd "$(MOBILE_DIR)" && "$(BUNDLE)" exec fastlane android beta $(PLAY_ARGS)'

android-bundle:
	@$(WITH_ENV) bash -eu -o pipefail -c 'cd "$(MOBILE_DIR)" && "$(BUNDLE)" check >/dev/null 2>&1 || "$(BUNDLE)" install'
	@$(WITH_ENV) bash -eu -o pipefail -c 'export JAVA_HOME="$${JAVA_HOME_ANDROID:-$(ANDROID_JAVA_HOME)}"; cd "$(MOBILE_DIR)" && "$(BUNDLE)" exec fastlane android build $(if $(strip $(VERSION_CODE)),version_code:"$(VERSION_CODE)")'

expo-test:
	@cd "$(MOBILE_DIR)" && npm test
	@cd "$(MOBILE_DIR)" && npx expo-doctor

expo-build:
	@cd "$(MOBILE_DIR)" && npm run typecheck
	@cd "$(MOBILE_DIR)" && npx expo export --platform ios --output-dir dist/ios

expo-web:
	@cd "$(MOBILE_DIR)" && npm run web:export

expo-iphone:
	@$(WITH_ENV) bash -eu -o pipefail -c ': "$${IPHONE_ID:?Set IPHONE_ID in .env}"; : "$${APPLE_TEAM_ID:?Set APPLE_TEAM_ID in .env}"; cd "$(MOBILE_DIR)"; npm run typecheck; npx expo prebuild --clean --platform ios; xcodebuild \
		-workspace ios/RobineWake.xcworkspace \
		-scheme RobineWake \
		-configuration Release \
		-destination "platform=iOS,id=$${IPHONE_ID}" \
		-derivedDataPath "../$(EXPO_IPHONE_DERIVED_DATA)" \
		DEVELOPMENT_TEAM="$${APPLE_TEAM_ID}" \
		-allowProvisioningUpdates \
		build; cd ..; xcrun devicectl device install app \
		--device "$${IPHONE_ID}" \
		--timeout 300 \
		"$(EXPO_IPHONE_APP)"; xcrun devicectl device process launch \
		--device "$${IPHONE_ID}" \
		--timeout 300 \
		fr.robine.wake'

button-build:
	$(WITH_ENV) $(PLATFORMIO) run --project-dir hardware/remote_button

button-upload:
	@test -n "$(PORT)" || { echo "PORT is required (example: make button-upload PORT=/dev/cu.usbmodem1234)" >&2; exit 1; }
	$(WITH_ENV) $(PLATFORMIO) run --project-dir hardware/remote_button --target upload --upload-port "$(PORT)"

button-monitor:
	@test -n "$(PORT)" || { echo "PORT is required (example: make button-monitor PORT=/dev/cu.usbmodem1234)" >&2; exit 1; }
	$(WITH_ENV) $(PLATFORMIO) device monitor --project-dir hardware/remote_button --port "$(PORT)" --baud 115200
