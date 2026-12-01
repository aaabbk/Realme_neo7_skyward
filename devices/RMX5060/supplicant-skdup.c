/* The stack call the phone's own libcrypto does not answer to.
 *
 * The supplicant on the phone's vendor partition was built against eight
 * stack calls; the libcrypto the recovery can reach answers seven of them by
 * their old names and has the eighth only as BoringSSL's OPENSSL_sk_dup,
 * which does the same work. This puts the old name on it, so the supplicant
 * links against the libcrypto that is there.
 */
typedef void *sk_stack;

extern sk_stack OPENSSL_sk_dup(const sk_stack stack);

sk_stack sk_dup(sk_stack stack)
{
    return OPENSSL_sk_dup(stack);
}
