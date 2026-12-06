package com.nearby.agent;

import android.app.Activity;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.res.Configuration;
import android.os.Build;
import android.view.View;
import android.view.Window;
import android.view.WindowInsetsController;

/** Light/dark theme selection: follow the system, or force light/dark. */
public final class ThemeManager {
    public static final int SYSTEM = 0;
    public static final int LIGHT = 1;
    public static final int DARK = 2;

    private static final String PREFS = "ui";
    private static final String KEY = "theme_mode";

    private ThemeManager() {}

    public static int mode(Context context) {
        return prefs(context).getInt(KEY, SYSTEM);
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    public static void setMode(Context context, int mode) {
        prefs(context).edit().putInt(KEY, mode).apply();
    }

    public static boolean isLight(Context context) {
        int mode = mode(context);
        if (mode == LIGHT) {
            return true;
        }
        if (mode == DARK) {
            return false;
        }
        int night = context.getResources().getConfiguration().uiMode
                & Configuration.UI_MODE_NIGHT_MASK;
        return night != Configuration.UI_MODE_NIGHT_YES;
    }

    public static Palette palette(Context context) {
        return isLight(context) ? Palette.LIGHT : Palette.DARK;
    }

    public static void apply(Activity activity) {
        activity.setTheme(isLight(activity) ? R.style.AppTheme_Light : R.style.AppTheme);
    }

    public static void applyDialog(Activity activity) {
        activity.setTheme(isLight(activity) ? R.style.DialogTheme_Light : R.style.DialogTheme);
    }

    public static void applyBars(Activity activity, Palette palette) {
        Window window = activity.getWindow();
        window.setStatusBarColor(palette.bg);
        window.setNavigationBarColor(palette.bg);
        View decor = window.peekDecorView();
        if (decor == null) {
            // Called before setContentView/attach; re-applied on window focus.
            return;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            WindowInsetsController controller = decor.getWindowInsetsController();
            if (controller != null) {
                int mask =
                        WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                                | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                controller.setSystemBarsAppearance(palette.light ? mask : 0, mask);
            }
            return;
        }
        int flags = palette.light ? View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR : 0;
        if (palette.light && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            flags |= View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
        }
        decor.setSystemUiVisibility(flags);
    }

    public static final class Palette {
        public static final Palette DARK =
                new Palette(
                        false,
                        0xFF0B0D10,
                        0xFF14171C,
                        0xFFE8ECF4,
                        0xFF8B93A3,
                        0xFF7C9CFF,
                        0xFF242C38,
                        0xFF141A23);
        public static final Palette LIGHT =
                new Palette(
                        true,
                        0xFFF4F6FA,
                        0xFFFFFFFF,
                        0xFF151A22,
                        0xFF5C6678,
                        0xFF3B6BFF,
                        0xFFD7DDE8,
                        0xFFFFFFFF);

        public final boolean light;
        public final int bg;
        public final int raised;
        public final int text;
        public final int dim;
        public final int accent;
        public final int line;
        public final int panel;

        private Palette(
                boolean light,
                int bg,
                int raised,
                int text,
                int dim,
                int accent,
                int line,
                int panel) {
            this.light = light;
            this.bg = bg;
            this.raised = raised;
            this.text = text;
            this.dim = dim;
            this.accent = accent;
            this.line = line;
            this.panel = panel;
        }
    }
}
