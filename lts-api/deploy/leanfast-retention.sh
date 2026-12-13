# leanfast retention: no bug bundles, no on-disk command store (ignored write failures: Store.put/get? swallow errors)
set -euo pipefail
V=0.2.0-rc9t-opts1; C=/var/lib/leanfast/config/$V/leanfast.json; ST=/var/lib/leanfast/state/store
sudo cp -p $C $C.pre-retention
sudo -u lf sed -i 's|^  "bug_dir": .*|  "bug_dir": null,|' $C
sudo grep -n '"bug_dir"' $C
sudo cp -p /etc/systemd/system/leanfastd.service /etc/systemd/system/leanfastd.service.pre-retention
sudo sed -i "s|^ReadOnlyPaths=/mnt/oma /srv/lts/work\$|ReadOnlyPaths=/mnt/oma /srv/lts/work $ST/commands|" /etc/systemd/system/leanfastd.service
grep -n ReadOnlyPaths /etc/systemd/system/leanfastd.service
sudo systemctl stop leanfastd
echo "purge: commands $(sudo find $ST/commands -type f | wc -l) files, bugs $(sudo find /var/lib/leanfast/bugs -mindepth 1 -maxdepth 1 | wc -l) bundles, audit $(sudo find $ST/audit -type f | wc -l), tmp $(sudo find $ST/tmp -type f | wc -l)"
sudo find $ST/commands -mindepth 1 -delete; sudo find /var/lib/leanfast/bugs -mindepth 1 -delete
sudo find $ST/audit $ST/tmp -mindepth 1 -type f -delete
sudo systemctl daemon-reload; sudo systemctl start leanfastd
for i in $(seq 1 60); do [ -S /run/leanfast/leanfastd.sock ] && break; sleep 1; done
systemctl is-active leanfastd
