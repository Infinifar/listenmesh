# JNA loads native entry points by name and inspects fields and callback signatures.
-keepattributes RuntimeVisibleAnnotations,InnerClasses,EnclosingMethod
# Native's desktop window helpers reference java.awt, absent on Android. Let R8
# discard them while retaining JNI callbacks and the names of live native methods.
-keep class !com.sun.jna.Native,!com.sun.jna.Native$AWT,com.sun.jna.* { *; }
-keep class com.sun.jna.Native { <fields>; private <methods>; }
-keepclassmembernames class com.sun.jna.Native { native <methods>; }
-keepclasseswithmembers class io.github.infinifar.listenmesh.* { native <methods>; }
-keep class io.github.infinifar.listenmesh.* extends com.sun.jna.Structure { *; }
-keep class io.github.infinifar.listenmesh.* implements com.sun.jna.Callback { *; }
# JNA instantiates callback output arguments such as ByteByReference reflectively.
-keep class com.sun.jna.ptr.* extends com.sun.jna.ptr.ByReference { public <init>(); }
