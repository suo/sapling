# Backup, restore and incidents

**One part of this has been run, once:** the restore of the database to a
point in time, on Google Cloud, as the drill at the end of that section,
on a deployment with test data. The clone was verified and served; it was
not handed to Terraform. Never run: that hand-over (step 4), a restore of
objects in the bucket, the loss of the instance, and anything on AWS.
Those parts are put together from the modules in `terraform/`, the
servers' source and the clouds' documentation as remembered. Run the drill
against your own deployment, with a repository you can afford to lose,
before real repositories go in, and correct this file from what you see.
The commands are for Google Cloud; the last section says what differs on
AWS.

## What is kept

| | What Terraform sets up | Reaches back |
|---|---|---|
| Database | Daily automated backups and binary logs: point-in-time recovery | 7 days (`database_backup_retention_days`) |
| Database, deleted | The automated backups are kept, and a final backup is taken | `database_final_backup_retention_days` (30) |
| Bucket | Object versioning: a deleted or overwritten object stays as an old version | 30 days (`bucket_noncurrent_version_retention_days`) |
| Bucket | Soft delete: a deleted version can still be restored | 30 days (`bucket_soft_delete_retention_days`; GCP) |
| Config | The config input and the Terraform variables, in your version control | as long as you keep them |
| Secrets | The database passwords, in the cloud's secret store. Tokens are not kept anywhere: only their hashes, in a Kubernetes Secret | until changed |

Nothing copies either store to a second region or a second account. An
account-wide loss or a deleted project is not covered.

## How the two stores fit together

A repository is rows in the database and blobs in the bucket. They are not
snapshotted together, and need not be:

- Blobs under `blobs/` are immutable and named by their content, and a
  server writes a blob before it writes the row that names it. So the
  bucket as it is now holds everything the database refers to at any
  earlier time, as long as nothing was deleted from the bucket since.
- The servers of this deployment never delete a blob. Only the bucket's
  lifecycle rule deletes, and only versions that were already replaced or
  deleted 30 days before.
- `mutable_blobs/` holds what maintenance commands write and overwrite: a
  preloaded commit graph, Git commit-graph caches, streaming-clone chunks,
  warm-up snapshots (found by reading the source, not by watching a
  restore). The three servers do not write there, and a deployment that
  runs none of those commands has nothing under that prefix: after a run of
  pushes, clones and LFS uploads against an object store emulator, every
  object was under `blobs/`. If you run
  them, run them again after a restore: their output from after the restore
  point describes commits the database no longer has.

That gives the rule: **restore the database to the point you want, and
leave the bucket as it is.** Never roll the bucket back to before the
database's point: rows would name blobs that are gone. Blobs written after
the point stay behind unused; they cost storage and do no harm.

## What a running server remembers

With `cacheSizeGb` above 0, each server pod keeps in memory the blobs and
mapping rows it has read or written, and is never told when one changes.
In normal operation none does: a blob, and a row that maps one commit
identity to another, is written once, and a missing blob or row is not
remembered as missing.

After anything that changes or removes stored data under the servers,
restart all of them
(`kubectl -n mononoke rollout restart deployment -l app.kubernetes.io/instance=mononoke`).
Until then each goes on serving what it remembers, for as long as that
stays in its cache:

- a restore of the database or of objects in the bucket (the procedures
  below stop the servers first);
- an `admin` command that derives data again in place, unlinks or
  overwrites a blob, or deletes mapping, commit graph or phase rows;
- rows changed by hand in the database.

Two things are remembered for a limited time although a write can change
them, and a replica can answer from before the write for that long: the
Sapling mutation history of a commit (an hour) and a mutable rename (a
minute). "No history" and "no rename" are not remembered.

## Restore the database to a point in time

For rows that were damaged or deleted: a bad migration, a mistaken command,
an attacker's push.

1. Stop the servers, so that nothing writes while you work. Data is not
   touched.

   ```sh
   kubectl -n mononoke scale deployment -l app.kubernetes.io/instance=mononoke --replicas=0
   kubectl -n mononoke wait --for=delete pod --timeout=10m \
       -l 'app.kubernetes.io/instance=mononoke,app.kubernetes.io/component in (mononoke,git-server,lfs-server)'
   ```

   The pods serve for their shutdown time first, and take pushes in it: a
   minute, and for a `git_server` with requests in flight up to five more.
   Wait for them to be gone.

2. Choose the time T, in UTC, just before the damage. T cannot be later
   than the latest time the instance can be recovered to, which trails the
   present by minutes (seven, at one reading):

   ```sh
   gcloud sql instances get-latest-recovery-time mononoke --project PROJECT
   ```

3. Make a new instance as of T. Point-in-time recovery does not rewind an
   instance; it clones it, under a new name and address.

   ```sh
   gcloud sql instances clone mononoke mononoke-restored \
       --point-in-time 2026-12-09T10:00:00Z --project PROJECT
   gcloud sql instances describe mononoke-restored --project PROJECT \
       --format='value(state,ipAddresses[0].ipAddress)'
   ```

   The clone has the databases, the users and their passwords as of T: a
   push made half a minute before T was in it, and nothing from after T.
   It has a new private address from the same range and no public one,
   and the source's settings, its deletion protection and its backup
   settings among them. It costs what the source costs for as long as it
   exists. Cloning a database of 30 MB took eight and a half minutes.

4. Hand the clone to Terraform in place of the old instance. The old one is
   not deleted: it leaves Terraform's state and stays, protected, until you
   have verified the restore and delete it by hand
   ([Delete an instance](#delete-an-instance)).

   ```sh
   cd terraform/gcp
   terraform state rm google_sql_database_instance.this google_sql_database.this \
       google_sql_database.bookmarks google_sql_user.admin
   # in mononoke.auto.tfvars:
   #   database_instance_name          = "mononoke-restored"
   #   database_admin_password_version = <one more than before>
   terraform import google_sql_database_instance.this projects/PROJECT/instances/mononoke-restored
   terraform import google_sql_database.this projects/PROJECT/instances/mononoke-restored/databases/mononoke
   terraform import google_sql_database.bookmarks projects/PROJECT/instances/mononoke-restored/databases/mononoke_bookmarks
   terraform import google_sql_user.admin PROJECT/mononoke-restored/%/mononoke_admin
   terraform plan    # must replace nothing; read it before you apply
   terraform apply
   ```

   The import addresses are the provider's formats as remembered: check
   them against its documentation. Raising the admin password's version
   makes the apply set a new admin password on the clone and in the secret
   store together; without it an imported user and the stored password can
   drift apart. Re-create the `mononoke-database-admin` Secret from it
   (README, "Give the cluster its secrets").

5. Point the deployment at the new address: take `helm_values` and
   `config_storage` from Terraform again, put the new host into the config
   input, render, and `helm upgrade` with `--set
   services.mononoke.replicas=0` and the same for `gitServer` and
   `lfsServer`, so that the config and the network policy change while the
   servers stay down. The address is in three places: the config's
   database host, the chart's `database.host`, and
   `networkPolicy.egress.database`, without which no pod reaches the
   clone. The migration hook runs against the clone and finds the schema
   in place: its log says "at version" for each schema, and "applied" for
   none.

6. Verify every repo before anyone can write, with the repo lifecycle
   runbook's oracle (`eden/mononoke/docs/6.7-repository-lifecycle.md`), as
   Jobs of the chart (README, "Add a repo"):

   ```sh
   # one per repo; each must end with "PASSED verify". A repo that had no
   # commits at T fails unless "--allow-empty" follows its name
   ... --set adminJob.command=mononoke_repo.py --set-json 'adminJob.args=["verify", "--repo", "NAME"]'
   # every Git repo still has its HEAD and its owner
   ... --set adminJob.command=admin --set-json 'adminJob.args=["bootstrap-repo", "--all-repos", "--check"]'
   ```

   A pass means every bookmark's commits, files and derived data load from
   the bucket: the database at T and the bucket fit. A failure names what
   is missing; restore that object's version (below) and verify again.
   In the drill a repo of a few commits took 15 seconds and one of 2,000
   commits a minute and a half.

7. Start the servers: `helm upgrade` without the replica overrides.

8. Tell the users. Every branch is where it was at T. Commits pushed after
   T are not on the server; whoever has them pushes them again. A Git
   client that fetched a commit from after T sees its branch move
   backwards and must not be told to force-push old state over new.

To go back less precisely but with less work, restore the latest automated
backup onto the same instance (`gcloud sql backups list --instance
mononoke`, then `gcloud sql backups restore ID --restore-instance
mononoke`): the address stays, nothing in Terraform or the config changes,
and steps 1, 6, 7 and 8 are all there is. You lose up to a day.

### Delete an instance

The instance you restored from, once the restore has held for as long as
you want a way back; or a clone you do not keep. Name it with care: the
commands do not ask.

```sh
gcloud sql instances describe INSTANCE --project PROJECT \
    --format='value(name,createTime,ipAddresses[0].ipAddress)'
gcloud sql instances patch INSTANCE --no-deletion-protection --project PROJECT
gcloud sql instances delete INSTANCE --project PROJECT
gcloud sql backups list --project PROJECT     # also those of deleted instances
```

The delete takes the final backup that the instance's settings ask for,
kept `database_final_backup_retention_days`; a request to delete without
one is refused. The instance's automated backups stay as well, for their
own retention.

### A restore drill

The restore above without keeping its result: the clone is verified and
served, then the deployment goes back to the instance it had, and the
clone is deleted. Terraform is not touched and nothing pushed is lost. It
is an outage while it runs: 15 minutes from stopping the servers to
serving the restored data in the one run so far, with a database of 30 MB,
of which the clone took eight and a half.

1. Note a repo's refs (`git ls-remote`), push something, note T, wait a
   few minutes, and push something you will recognise: the damage.
2. Steps 1 to 3 above, once T can be recovered to.
3. Step 5 by hand, as Terraform does not know the clone: render the config
   input with the clone's address as the database host, and `helm upgrade`
   with the bundle, the three `replicas=0` overrides, and

   ```sh
   --set database.host=ADDRESS \
   --set-json 'networkPolicy.egress.database=[{"ipBlock":{"cidr":"ADDRESS/32"}}]'
   ```

4. Steps 6 and 7 with the same values. The repo's refs must be those you
   noted, with the push from before T and without the damage, and a clone
   of it must pass `git fsck`.
5. Go back: `helm upgrade` with the values the deployment had. It replaces
   every server pod, so none remembers the clone's data. The damage is
   there again; what was pushed to the clone is not.
6. Delete the clone, as above.

## Restore objects in the bucket

For blobs deleted by a mistake or an attacker. The servers themselves never
delete, so a missing blob always has an outside cause: find it first.

```sh
# what was deleted, and when
gcloud storage ls --all-versions gs://BUCKET/blobs/ | head
# bring one version back as the live object
gcloud storage cp gs://BUCKET/blobs/KEY#GENERATION gs://BUCKET/blobs/KEY
# versions removed for good within the soft-delete window
gcloud storage ls --soft-deleted gs://BUCKET/blobs/
gcloud storage restore gs://BUCKET/blobs/KEY#GENERATION
```

For many objects, restore every version deleted since the incident began,
then run the verification of step 6 for every repo. Restoring too much is
harmless: a blob's name is the hash of its content.

A blob that was overwritten with other bytes under the same key (possible
only for someone with write access to the bucket) shows as a `FAILED walk`
in the verification; the version before the overwrite is the good one.

## The database instance is gone

The instance has deletion protection in Terraform and in the cloud's API,
so this takes a deliberate act or a lost project. If it happens, the
automated backups and the final backup outlive the instance:

```sh
gcloud sql backups list --project PROJECT        # should include those of the deleted instance
# create an instance, then restore a backup into it
gcloud sql backups restore BACKUP_ID --restore-instance NEW_INSTANCE --project PROJECT
```

Then continue from step 4 above. What was written after that backup is
lost: the binary logs went with the instance.

## Incidents

Suspect one user's token: delete its entry from `tokens.json` in the
`mononoke-auth` Secret. The servers stop accepting it within a minute or
two. Give the user a new one.

Suspect more than that, in this order:

1. **Stop access.** Either take the service offline, which is the scale to
   zero of step 1 above; or keep it up and revoke every token, by
   replacing the token file with `{"tokens": []}` (with OIDC, also remove
   the issuers from `auth.oidc` and upgrade). Every request then gets 401;
   health checks still pass.
2. **Keep the evidence.** Take a database backup now (`gcloud sql backups
   create --instance mononoke`), and do not delete pods, logs or object
   versions. The request log of each server (JSON lines on stdout, in the
   cluster's log store) has who did what; the database's bookmark update
   log has every branch move. Data access logs for the bucket are off
   unless you turned them on in the project.
3. **Find the extent.** Which identities, since when, from where. Compare
   each repo's branches with what its users have locally. A client of a
   published deployment shows the address of its network's endpoint, not
   its own (README, "Publish to networks with no route to this one").
4. **Rotate everything** the attacker could have read: both database
   passwords (README, "Rotate a secret", with `replace`), the servers' TLS
   key, every user token (mint new ones; old entries stay deleted), and
   whatever credentials the people who apply Terraform or run `kubectl`
   use. Review who can read the Terraform state bucket, the secret store
   and the image registry.
5. **Restore** if anything was changed: the database to before the
   incident (above), deleted blobs from their versions, then verify every
   repo.
6. **Reopen**: start the servers, hand out tokens, and say what was lost.

## On AWS

The same rule and order hold. What differs, also unrun:

- Point-in-time recovery: `aws rds restore-db-instance-to-point-in-time
  --source-db-instance-identifier mononoke --target-db-instance-identifier
  mononoke-restored --restore-time T` makes the new instance. Give it the
  module's subnet group, security group and parameter group on that
  command line: a restore does not copy them. Adopt it with
  `database_instance_name` and `terraform import aws_db_instance.this
  mononoke-restored`, after `terraform state rm aws_db_instance.this`.
- A deleted instance leaves its automated backups and a final snapshot
  named `NAME-final`.
- A deleted object is a delete marker over its old versions: remove the
  marker (`aws s3api delete-object --version-id MARKER`) to bring the
  object back. There is no soft delete after that; the lifecycle rule
  removes old versions after 30 days.
