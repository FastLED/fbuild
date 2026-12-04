#include <Arduino.h>

void setup() {
    Serial.begin(115200);
    delay(200);
    Serial.println("fbuild-boot-proof up");
}

void loop() {
    Serial.println("fbuild-boot-proof tick");
    delay(1000);
}
