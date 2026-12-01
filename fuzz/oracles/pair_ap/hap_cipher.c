/*
 * HAP (HomeKit Accessory Protocol / AirPlay 2) RTSP session block cipher
 * transcribed from pair_ap's `pair_homekit.c` (OpenSSL EVP_chacha20_poly1305).
 *
 * Each frame is split into blocks of at most 1024 bytes:
 *   [2-byte LE block_len (AAD)] [ciphertext (block_len bytes)] [16-byte Poly1305 tag]
 * Nonce for block `counter` is [0, 0, 0, 0, counter as 8-byte little-endian].
 */
#include <openssl/evp.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#define HAP_MAX_BLOCK 1024
#define HAP_TAG_LEN 16

static void hap_nonce(uint64_t counter, uint8_t nonce[12]) {
  memset(nonce, 0, 4);
  for (int i = 0; i < 8; i++) {
    nonce[4 + i] = (uint8_t)((counter >> (8 * i)) & 0xFF);
  }
}

/*
 * Decrypt a concatenated sequence of HAP encrypted blocks.
 * Updates *counter for each block decrypted.
 * Returns total plaintext bytes (>= 0) on success, or < 0 on error.
 */
int pair_ap_hap_decrypt(
    const uint8_t key[32],
    uint64_t *counter,
    const uint8_t *in,
    size_t in_len,
    uint8_t *out,
    size_t out_cap) {
  size_t pos = 0;
  size_t out_pos = 0;

  while (pos < in_len) {
    if (in_len - pos < 2 + HAP_TAG_LEN)
      return -1;
    uint16_t block_len = (uint16_t)in[pos] | ((uint16_t)in[pos + 1] << 8);
    if (block_len > HAP_MAX_BLOCK)
      return -2;
    if (in_len - pos < (size_t)2 + block_len + HAP_TAG_LEN)
      return -3;
    if (out_pos + block_len > out_cap)
      return -4;

    const uint8_t *aad = in + pos;
    const uint8_t *cipher = in + pos + 2;
    const uint8_t *tag = cipher + block_len;
    uint8_t nonce[12];
    hap_nonce(*counter, nonce);

    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    if (!ctx)
      return -5;

    int ok = 0;
    int len = 0;
    int final_len = 0;

    if (EVP_DecryptInit_ex(ctx, EVP_chacha20_poly1305(), NULL, NULL, NULL) != 1)
      goto done;
    if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_IVLEN, 12, NULL) != 1)
      goto done;
    if (EVP_DecryptInit_ex(ctx, NULL, NULL, key, nonce) != 1)
      goto done;
    if (EVP_DecryptUpdate(ctx, NULL, &len, aad, 2) != 1)
      goto done;
    if (block_len > 0) {
      if (EVP_DecryptUpdate(ctx, out + out_pos, &len, cipher, (int)block_len) != 1)
        goto done;
    } else {
      len = 0;
    }
    if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_TAG, HAP_TAG_LEN, (void *)tag) != 1)
      goto done;
    if (EVP_DecryptFinal_ex(ctx, out + out_pos + len, &final_len) != 1)
      goto done;

    ok = 1;
  done:
    EVP_CIPHER_CTX_free(ctx);
    if (!ok)
      return -6;

    (*counter)++;
    pos += (size_t)2 + block_len + HAP_TAG_LEN;
    out_pos += (size_t)(len + final_len);
  }

  return (int)out_pos;
}

/*
 * Encrypt plaintext into HAP blocks (at most 1024 bytes per block).
 * Updates *counter for each block encrypted.
 * Returns total ciphertext bytes (>= 0) on success, or < 0 on error.
 */
int pair_ap_hap_encrypt(
    const uint8_t key[32],
    uint64_t *counter,
    const uint8_t *in,
    size_t in_len,
    uint8_t *out,
    size_t out_cap) {
  size_t pos = 0;
  size_t out_pos = 0;

  if (in_len == 0)
    return 0;

  while (pos < in_len) {
    size_t rem = in_len - pos;
    uint16_t block_len = rem > HAP_MAX_BLOCK ? HAP_MAX_BLOCK : (uint16_t)rem;
    if (out_pos + 2 + block_len + HAP_TAG_LEN > out_cap)
      return -1;

    uint8_t *aad = out + out_pos;
    aad[0] = (uint8_t)(block_len & 0xFF);
    aad[1] = (uint8_t)((block_len >> 8) & 0xFF);
    uint8_t *cipher = aad + 2;
    uint8_t *tag = cipher + block_len;
    uint8_t nonce[12];
    hap_nonce(*counter, nonce);

    EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
    if (!ctx)
      return -2;

    int ok = 0;
    int len = 0;
    int final_len = 0;

    if (EVP_EncryptInit_ex(ctx, EVP_chacha20_poly1305(), NULL, NULL, NULL) != 1)
      goto done;
    if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_IVLEN, 12, NULL) != 1)
      goto done;
    if (EVP_EncryptInit_ex(ctx, NULL, NULL, key, nonce) != 1)
      goto done;
    if (EVP_EncryptUpdate(ctx, NULL, &len, aad, 2) != 1)
      goto done;
    if (EVP_EncryptUpdate(ctx, cipher, &len, in + pos, (int)block_len) != 1)
      goto done;
    if (EVP_EncryptFinal_ex(ctx, cipher + len, &final_len) != 1)
      goto done;
    if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_GET_TAG, HAP_TAG_LEN, tag) != 1)
      goto done;

    ok = 1;
  done:
    EVP_CIPHER_CTX_free(ctx);
    if (!ok)
      return -3;

    (*counter)++;
    pos += block_len;
    out_pos += (size_t)2 + block_len + HAP_TAG_LEN;
  }

  return (int)out_pos;
}
