# Keep native JNI entry points and callbacks invoked from Rust (`loopcraft-android`).
-keep class ai.storyteller.loopcraft.MainActivity {
    native <methods>;
    void openSafPicker(int, int, java.lang.String, java.lang.String);
    void writeBackToSaf(java.lang.String, java.lang.String, boolean);
    void moveTaskToBackSafely();
    void setSystemBarLight(boolean);
    void setPointerIconType(int);
    float getFontScale();
    boolean isReduceMotion();
    int getWindowWidthPx();
    int getWindowHeightPx();
}

-keep class com.google.androidgamesdk.GameActivity { *; }
