# pintt-catch

替 pintt-imager 代抓圖片的小型中繼。正式機連某些圖床有網路問題（例如路由不通、逾時）時，
在另一台連得到的機器跑這個服務，後台設定那些圖床改走這裡。

它不做任何處理：圖床回什麼就原樣回傳（不跟隨轉址），白名單、去除中繼資料、壓縮都還是在 pintt-imager 做。

## 部署

```sh
cp .env.example .env   # 填 LISTEN（本機的內網 IP:埠）與 ALLOW_IPS（正式機的 IP）
docker compose up -d --build
curl -s http://127.0.0.1:8790/healthz   # LISTEN 是 127.0.0.1 時；否則從正式機測
```

再到 pintt 後台「設定 → 圖片」：

- `imager.catch.addr`：本服務的 `IP:埠`
- `imager.catch.hosts`：要改走本服務的網域，例如 `imgur.com`（含 `i.imgur.com` 等子網域）

這兩個都填了才會生效；清空任一個就恢復直接抓。網域仍必須在 pintt 的圖床白名單內。

## 介面

`GET /fetch?url=<https 網址>`

- 圖床的回應原樣回傳（狀態碼、`Content-Type`、`Location`、內容），並加上 `x-catch-upstream: 1`
- 本服務自己的錯誤帶 `x-catch-error`：`upstream`（502，連不到圖床，可重試）、`too-large`（413）、
  `bad-request`（400，網址不合規則）、`forbidden`（403，來源 IP 不在 ALLOW_IPS）

`GET /healthz`：回 `ok`（本機也可以呼叫）

## 安全

- 只接受 `ALLOW_IPS` 的來源 IP；請只監聽內網／VPN 位址，不要對公網開放
- 只抓 https、預設埠、網域名稱（不能是 IP）、不含帳密的網址；`ALLOW_HOSTS` 限制可抓的網域
- 自訂 DNS 解析，只連公網位址，不能被拿來連內網
- 不跟隨轉址、單張大小上限、逾時 90 秒、同時處理數上限

## 授權

AGPL-3.0-or-later
