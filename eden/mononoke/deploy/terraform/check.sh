#!/bin/sh
# Format, validate and test both modules, with mocked providers: nothing is
# applied and no cloud is contacted. Also checks that
#   * each resource of tests/protected.txt refuses to be destroyed or
#     replaced when that is planned;
#   * no password is a resource, which the state would hold;
#   * the example variable files are complete and valid, and the private
#     one creates nothing with an external address;
#   * the modules declare the same variables and outputs wherever the
#     concept is shared, so the chart and render_config.py consume either.
#
#   deploy/terraform/check.sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
cd "$here"

# The mocks of a module's tests: everything before the first run.
mocks() {
    sed -n '/^run "/q;p' tests/outputs.tftest.hcl | sed '/^variables {/,/^}/d'
}
required_variables() {
    sed -n '/^variables {/,/^}/p' tests/outputs.tftest.hcl
}

terraform fmt -check -recursive .
for module in gcp aws; do
    (
        cd "$module"
        terraform init -backend=false -input=false > /dev/null
        terraform validate -no-color > /dev/null
        terraform test -no-color > /dev/null

        generated=tests-generated
        rm -rf "$generated"
        trap 'rm -rf "$generated"' EXIT
        mkdir "$generated"

        # A plan that replaces a protected resource must fail.
        count=0
        while read -r address; do
            count=$((count + 1))
            {
                mocks
                required_variables
                printf 'run "apply" {\n  command = apply\n}\n'
                printf 'run "replace" {\n  command = plan\n  plan_options {\n    replace = [%s]\n  }\n}\n' "$address"
            } > "$generated/protected-$count.tftest.hcl"
        done < tests/protected.txt
        # The message is wrapped; compare it on one line.
        output=$(terraform test -no-color -test-directory="$generated" 2>&1 | tr -s '\n ' '  ' || true)
        while read -r address; do
            echo "$output" | grep -qF "Resource $address has lifecycle.prevent_destroy set" || {
                echo "$module: $address can be destroyed" >&2
                exit 1
            }
        done < tests/protected.txt
        rm -f "$generated"/*

        if grep -n '^resource "random_password"' ./*.tf; then
            echo "$module: a password resource is stored in the state; use an ephemeral one" >&2
            exit 1
        fi

        for example in examples/*.tfvars; do
            {
                mocks
                printf 'run "apply" {\n  command = apply\n'
                # What an example promises, beside being valid.
                [ ! -f "${example%.tfvars}.assert" ] || cat "${example%.tfvars}.assert"
                printf '}\n'
            } > "$generated/example.tftest.hcl"
            terraform test -no-color -test-directory="$generated" -var-file="$example" > "$generated/example.log" 2>&1 || {
                echo "$module: $example does not apply, or not as it says:" >&2
                cat "$generated/example.log" >&2
                exit 1
            }
        done
    )
    promises=$(find "$module/examples" -name '*.assert' | wc -l)
    echo "$module: fmt, validate and test ok; $(wc -l < "$module/tests/protected.txt") protected resources refuse replacement; examples valid, $promises held to what it promises"
done

names() {
    grep -h "^$1 \"" "$2"/*.tf | sed -E "s/^$1 \"([^\"]+)\".*/\1/" | sort
}

# What only one cloud has.
gcp_only_variables="bucket_soft_delete_retention_days cluster_logging_components cluster_monitoring_components cluster_zone control_plane_access control_plane_cidr database_edition database_final_backup_retention_days database_zone dns_zone enable_apis enable_nat internal_client_cidrs pods_cidr project psc_consumer_projects psc_nat_cidr services_cidr"
aws_only_variables="certificate_validation_zone_id"
gcp_only_outputs="cluster_dns_endpoint database_ca_certificate dns_records load_balancer_addresses psc_nat_subnets service_attachments_command"
aws_only_outputs="oidc_provider_arn vpc_id"

status=0
for name in $(names variable gcp); do
    case " $gcp_only_variables " in *" $name "*) continue ;; esac
    names variable aws | grep -qx "$name" || { echo "variable $name is in gcp only" >&2; status=1; }
done
for name in $(names variable aws); do
    case " $aws_only_variables " in *" $name "*) continue ;; esac
    names variable gcp | grep -qx "$name" || { echo "variable $name is in aws only" >&2; status=1; }
done
for name in $(names output gcp); do
    case " $gcp_only_outputs " in *" $name "*) continue ;; esac
    names output aws | grep -qx "$name" || { echo "output $name is in gcp only" >&2; status=1; }
done
for name in $(names output aws); do
    case " $aws_only_outputs " in *" $name "*) continue ;; esac
    names output gcp | grep -qx "$name" || { echo "output $name is in aws only" >&2; status=1; }
done
[ "$status" -eq 0 ] && echo "shared variables and outputs match"
exit "$status"
