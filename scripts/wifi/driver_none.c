/*
 * Takes the place of src/drivers/driver_none.c in hostapd: a card without a radio.
 *
 * What a card would send in the air goes to a UDP port of this machine, where the bench plays the
 * air, the hardware encryption of the access point, and the attacker. Everything else is the real
 * hostapd. The first byte of each packet tells what it is:
 *
 *   to the bench    B beacon, M management frame, E handshake message, K key
 *   from the bench  M management frame, E handshake message
 */
#include "includes.h"
#include <netinet/in.h>

#include "common.h"
#include "eloop.h"
#include "driver.h"

struct card {
	struct hostapd_data *hapd;
	int sock;
	u8 own[ETH_ALEN];
};

struct sent {
	struct card *card;
	size_t len;
	u8 frame[];
};

static void tell(struct card *card, char kind, const u8 *a, size_t a_len, const u8 *b, size_t b_len)
{
	u8 packet[4096];

	if (1 + a_len + b_len > sizeof(packet))
		return;
	packet[0] = kind;
	os_memcpy(packet + 1, a, a_len);
	os_memcpy(packet + 1 + a_len, b, b_len);
	if (send(card->sock, packet, 1 + a_len + b_len, 0) < 0)
		wpa_printf(MSG_ERROR, "card: send: %s", strerror(errno));
}

static void hear(int sock, void *eloop_ctx, void *sock_ctx)
{
	struct card *card = eloop_ctx;
	u8 packet[4096];
	ssize_t len = recv(sock, packet, sizeof(packet), 0);
	union wpa_event_data event;

	if (len > 1 && packet[0] == 'M') {
		os_memset(&event, 0, sizeof(event));
		event.rx_mgmt.frame = packet + 1;
		event.rx_mgmt.frame_len = len - 1;
		event.rx_mgmt.link_id = -1;
		wpa_supplicant_event(card->hapd, EVENT_RX_MGMT, &event);
	} else if (len > 1 + ETH_ALEN && packet[0] == 'E') {
		drv_event_eapol_rx(card->hapd, packet + 1, packet + 1 + ETH_ALEN, len - 1 - ETH_ALEN);
	}
}

/* hostapd goes on once the card says that the station has received the frame. */
static void received(void *eloop_ctx, void *timeout_ctx)
{
	struct sent *sent = eloop_ctx;
	const struct ieee80211_hdr *hdr = (const void *) sent->frame;
	u16 fc = le_to_host16(hdr->frame_control);
	union wpa_event_data event;

	os_memset(&event, 0, sizeof(event));
	event.tx_status.type = WLAN_FC_GET_TYPE(fc);
	event.tx_status.stype = WLAN_FC_GET_STYPE(fc);
	event.tx_status.dst = hdr->addr1;
	event.tx_status.data = sent->frame;
	event.tx_status.data_len = sent->len;
	event.tx_status.ack = 1;
	event.tx_status.link_id = -1;
	wpa_supplicant_event(sent->card->hapd, EVENT_TX_STATUS, &event);
	os_free(sent);
}

static void * card_init(struct hostapd_data *hapd, struct wpa_init_params *params)
{
	struct sockaddr_in bench = { .sin_family = AF_INET };
	const char *port = getenv("EXO_AIR_PORT");
	struct card *card = os_zalloc(sizeof(*card));

	if (!card || !port)
		return NULL;
	card->hapd = hapd;
	card->sock = socket(AF_INET, SOCK_DGRAM, 0);
	bench.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
	bench.sin_port = htons(atoi(port));
	if (card->sock < 0 || connect(card->sock, (struct sockaddr *) &bench, sizeof(bench)) < 0)
		return NULL;
	hwaddr_aton("02:00:00:00:00:01", card->own);
	os_memcpy(params->own_addr, card->own, ETH_ALEN);
	eloop_register_read_sock(card->sock, hear, card, NULL);
	return card;
}

static void card_deinit(void *priv)
{
	struct card *card = priv;

	eloop_unregister_read_sock(card->sock);
	close(card->sock);
	os_free(card);
}

static int card_send_mlme(void *priv, const u8 *data, size_t len, int noack, unsigned int freq,
			  const u16 *csa_offs, size_t csa_offs_len, int no_encrypt, unsigned int wait, int link_id)
{
	struct sent *sent = os_malloc(sizeof(*sent) + len);

	tell(priv, 'M', data, len, NULL, 0);
	if (!sent)
		return -1;
	sent->card = priv;
	sent->len = len;
	os_memcpy(sent->frame, data, len);
	return eloop_register_timeout(0, 1000, received, sent, NULL);
}

static int card_send_eapol(void *priv, const u8 *addr, const u8 *data, size_t len, int encrypt,
			   const u8 *own_addr, u32 flags, int link_id)
{
	u8 head[ETH_ALEN + 1];

	os_memcpy(head, addr, ETH_ALEN);
	head[ETH_ALEN] = encrypt;
	tell(priv, 'E', head, sizeof(head), data, len);
	return 0;
}

static int card_set_key(void *priv, struct wpa_driver_set_key_params *params)
{
	u8 head[2 + ETH_ALEN] = { params->key_idx, params->alg != WPA_ALG_NONE };

	os_memset(head + 2, 0xff, ETH_ALEN);
	if (params->addr)
		os_memcpy(head + 2, params->addr, ETH_ALEN);
	tell(priv, 'K', head, sizeof(head), params->key, params->alg == WPA_ALG_NONE ? 0 : params->key_len);
	return 0;
}

static int card_set_ap(void *priv, struct wpa_driver_ap_params *params)
{
	tell(priv, 'B', params->head, params->head_len, params->tail, params->tail_len);
	return 0;
}

static int leave(struct card *card, u16 kind, const u8 *own, const u8 *addr, u16 reason)
{
	struct ieee80211_mgmt frame;

	os_memset(&frame, 0, sizeof(frame));
	frame.frame_control = IEEE80211_FC(WLAN_FC_TYPE_MGMT, kind);
	os_memcpy(frame.da, addr, ETH_ALEN);
	os_memcpy(frame.sa, own, ETH_ALEN);
	os_memcpy(frame.bssid, own, ETH_ALEN);
	frame.u.deauth.reason_code = host_to_le16(reason);
	return card_send_mlme(card, (u8 *) &frame, IEEE80211_HDRLEN + sizeof(frame.u.deauth), 0, 0, NULL, 0, 0, 0, -1);
}

static int card_deauth(void *priv, const u8 *own, const u8 *addr, u16 reason, int link_id)
{
	return leave(priv, WLAN_FC_STYPE_DEAUTH, own, addr, reason);
}

static int card_disassoc(void *priv, const u8 *own, const u8 *addr, u16 reason)
{
	return leave(priv, WLAN_FC_STYPE_DISASSOC, own, addr, reason);
}

static int card_get_capa(void *priv, struct wpa_driver_capa *capa)
{
	os_memset(capa, 0, sizeof(*capa));
	capa->flags = WPA_DRIVER_FLAGS_AP;
	capa->key_mgmt = WPA_DRIVER_CAPA_KEY_MGMT_WPA2_PSK | WPA_DRIVER_CAPA_KEY_MGMT_WPA_PSK;
	capa->enc = WPA_DRIVER_CAPA_ENC_CCMP | WPA_DRIVER_CAPA_ENC_TKIP | WPA_DRIVER_CAPA_ENC_BIP;
	return 0;
}

static struct hostapd_hw_modes * card_modes(void *priv, u16 *count, u16 *flags, u8 *dfs)
{
	static const int rates[] = { 10, 20, 55, 110, 60, 90, 120, 180, 240, 360, 480, 540 };
	struct hostapd_hw_modes *mode = os_zalloc(sizeof(*mode));

	*count = 1;
	*flags = 0;
	*dfs = 0;
	mode->mode = HOSTAPD_MODE_IEEE80211G;
	mode->num_channels = 1;
	mode->channels = os_zalloc(sizeof(*mode->channels));
	mode->channels[0].chan = 6;
	mode->channels[0].freq = 2437;
	dl_list_init(&mode->channels[0].survey_list);
	mode->num_rates = ARRAY_SIZE(rates);
	mode->rates = os_memdup(rates, sizeof(rates));
	return mode;
}

static int card_add(void *priv, struct hostapd_sta_add_params *params) { return 0; }
static int card_remove(void *priv, const u8 *addr) { return 0; }
static int card_flags(void *priv, const u8 *addr, unsigned int total, unsigned int or, unsigned int and) { return 0; }

const struct wpa_driver_ops wpa_driver_none_ops = {
	.name = "none",
	.desc = "card without a radio, for the Exo-OS bench",
	.hapd_init = card_init,
	.hapd_deinit = card_deinit,
	.send_mlme = card_send_mlme,
	.hapd_send_eapol = card_send_eapol,
	.set_key = card_set_key,
	.set_ap = card_set_ap,
	.sta_deauth = card_deauth,
	.sta_disassoc = card_disassoc,
	.get_capa = card_get_capa,
	.get_hw_feature_data = card_modes,
	.sta_add = card_add,
	.sta_remove = card_remove,
	.sta_set_flags = card_flags,
};
