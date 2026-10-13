package dev.anyremote.research.fixture;

import android.app.Activity;
import android.app.role.RoleManager;
import android.companion.AssociationInfo;
import android.companion.AssociationRequest;
import android.companion.CompanionDeviceManager;
import android.content.Intent;
import android.content.IntentSender;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.content.pm.PermissionInfo;
import android.os.Bundle;
import android.os.Process;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.util.UUID;

/** Public API-only negative probe. Declaring privileged permissions does not grant them. */
public final class CompanionProbeActivity extends Activity {
    private static final String REQUEST = "android.permission.REQUEST_COMPANION_PROFILE_APP_STREAMING";
    private static final String CREATE = "android.permission.CREATE_VIRTUAL_DEVICE";
    private static final String PROFILE = AssociationRequest.DEVICE_PROFILE_APP_STREAMING;
    private final String instance = UUID.randomUUID().toString();
    private TextView output;

    private void report(String event, Object... fields) {
        EventLog.write(this, instance, event, fields);
        StringBuilder line = new StringBuilder(event);
        for (int i = 0; i < fields.length; i += 2) line.append(" ").append(fields[i]).append("=").append(fields[i + 1]);
        output.append(line + "\n");
    }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        ScrollView scroll = new ScrollView(this);
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(24, 64, 24, 32);
        scroll.addView(content);
        output = new TextView(this);
        output.setTextIsSelectable(true);
        content.addView(output);
        Button inspect = new Button(this);
        inspect.setText("Inspect identity and permissions");
        inspect.setOnClickListener(view -> inspect());
        content.addView(inspect);
        Button request = new Button(this);
        request.setText("Attempt app-streaming association");
        request.setOnClickListener(view -> associate());
        content.addView(request);
        setContentView(scroll);
        inspect();
        if (state == null) command(getIntent());
    }

    @Override public void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        command(intent);
    }

    private void command(Intent intent) {
        String command = intent.getStringExtra("command");
        if ("associate".equals(command)) associate();
        else if ("inspect".equals(command)) inspect();
    }

    private void inspect() {
        ApplicationInfo application = getApplicationInfo();
        report("companionIdentity", "processUid", Process.myUid(), "applicationUid", application.uid,
                "applicationFlags", application.flags, "systemApp", (application.flags & ApplicationInfo.FLAG_SYSTEM) != 0,
                "updatedSystemApp", (application.flags & ApplicationInfo.FLAG_UPDATED_SYSTEM_APP) != 0,
                "sourceDir", application.sourceDir, "companionFeature", getPackageManager().hasSystemFeature(
                        PackageManager.FEATURE_COMPANION_DEVICE_SETUP));
        for (String permission : new String[]{REQUEST, CREATE}) {
            try {
                PermissionInfo info = getPackageManager().getPermissionInfo(permission, 0);
                report("companionPermission", "permission", permission, "protectionLevel", info.protectionLevel,
                        "protection", info.getProtection(), "protectionFlags", info.getProtectionFlags(),
                        "grantResult", checkSelfPermission(permission), "declared", true);
            } catch (PackageManager.NameNotFoundException error) {
                report("companionPermissionMissing", "permission", permission, "error", error.toString());
            }
        }
        RoleManager roles = getSystemService(RoleManager.class);
        report("companionRole", "role", PROFILE, "available", roles != null && roles.isRoleAvailable(PROFILE),
                "held", roles != null && roles.isRoleHeld(PROFILE));
    }

    private void associate() {
        inspect();
        CompanionDeviceManager manager = getSystemService(CompanionDeviceManager.class);
        if (manager == null) {
            report("companionServiceMissing");
            return;
        }
        AssociationRequest request = new AssociationRequest.Builder().setDeviceProfile(PROFILE)
                .setSelfManaged(false).build();
        report("companionAssociateAttempt", "profile", PROFILE, "selfManaged", request.isSelfManaged());
        try {
            manager.associate(request, getMainExecutor(), new CompanionDeviceManager.Callback() {
                @Override public void onAssociationPending(IntentSender sender) {
                    // Do not initiate pairing if this environment unexpectedly passes the gate.
                    report("companionAssociationPending", "confirmationLaunched", false);
                }

                @Override public void onAssociationCreated(AssociationInfo association) {
                    report("companionAssociationCreated", "associationId", association.getId(),
                            "profile", association.getDeviceProfile(), "selfManaged", association.isSelfManaged());
                    // This instrument owns the new association and immediately cleans it up.
                    try {
                        manager.disassociate(association.getId());
                        report("companionAssociationReleased", "associationId", association.getId());
                    } catch (RuntimeException error) {
                        report("companionAssociationCleanupError", "associationId", association.getId(), "error", error.toString());
                    }
                }

                @Override public void onFailure(CharSequence error) {
                    report("companionAssociationFailure", "error", error == null ? "" : error.toString());
                }

                @Override public void onFailure(int code, CharSequence error) {
                    report("companionAssociationFailureCode", "code", code, "error", error == null ? "" : error.toString());
                }
            });
            report("companionAssociateReturned");
        } catch (RuntimeException error) {
            report("companionAssociateException", "exceptionClass", error.getClass().getName(), "error", error.toString());
        }
    }
}
