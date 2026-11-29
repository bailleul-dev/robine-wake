################################################################################
#
# robine-airplayd
#
################################################################################

ROBINE_AIRPLAYD_VERSION = local
# The distribution directory staged by `make dist`, shared with robine-wake.
ROBINE_AIRPLAYD_SITE = $(call qstrip,$(BR2_PACKAGE_ROBINE_WAKE_DIST_DIR))
ROBINE_AIRPLAYD_SITE_METHOD = local
ROBINE_AIRPLAYD_LICENSE = Proprietary

define ROBINE_AIRPLAYD_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/bin/robine-airplayd $(TARGET_DIR)/usr/bin/robine-airplayd
endef

$(eval $(generic-package))
