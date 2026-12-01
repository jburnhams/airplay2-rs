/*
 * AirPlay 2 RTP audio decryption transcribed from Shairport Sync's `rtp.c`
 * (lines 1635-1665, `rtp_realtime_audio_receiver` / `ciphered_audio_alt`).
 *
 * Uses OpenSSL's EVP_chacha20_poly1305 instead of libsodium so the fuzz
 * workspace needs no extra system libraries beyond libssl-dev.
 */
#include <openssl/evp.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

/*
 * Decrypt a complete AirPlay 2 RTP audio packet:
 *   [12-byte RTP header] [ciphertext (N bytes)] [16-byte Poly1305 tag] [8-byte nonce]
 *
 * AAD is bytes 4..12 (RTP timestamp + SSRC).
 * Nonce is 4 zero bytes followed by the trailing 8-byte nonce.
 *
 * Returns plaintext length (>= 0) on success, or < 0 on authentication / format error.
 */
int shairport_ap2_rtp_decrypt(
    const uint8_t key[32],
    const uint8_t *packet,
    size_t packet_len,
    uint8_t *out,
    size_t out_cap) {
  /* Minimum packet: 12 header + 16 tag + 8 nonce = 36 bytes */
  if (packet_len < 36)
    return -1;

  size_t cipher_len = packet_len - 12 - 16 - 8;
  if (cipher_len > out_cap)
    return -2;

  const uint8_t *aad = packet + 4;
  const uint8_t *cipher = packet + 12;
  const uint8_t *tag = packet + 12 + cipher_len;
  uint8_t nonce[12];
  memset(nonce, 0, 4);
  memcpy(nonce + 4, packet + packet_len - 8, 8);

  EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
  if (!ctx)
    return -3;

  int ok = 0;
  int len = 0;
  int final_len = 0;

  if (EVP_DecryptInit_ex(ctx, EVP_chacha20_poly1305(), NULL, NULL, NULL) != 1)
    goto done;
  if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_IVLEN, 12, NULL) != 1)
    goto done;
  if (EVP_DecryptInit_ex(ctx, NULL, NULL, key, nonce) != 1)
    goto done;
  if (EVP_DecryptUpdate(ctx, NULL, &len, aad, 8) != 1)
    goto done;
  if (cipher_len > 0) {
    if (EVP_DecryptUpdate(ctx, out, &len, cipher, (int)cipher_len) != 1)
      goto done;
  } else {
    len = 0;
  }
  if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_TAG, 16, (void *)tag) != 1)
    goto done;
  if (EVP_DecryptFinal_ex(ctx, out + len, &final_len) != 1)
    goto done;

  ok = 1;
done:
  EVP_CIPHER_CTX_free(ctx);
  return ok ? (len + final_len) : -4;
}
